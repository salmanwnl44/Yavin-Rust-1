# Architecture and migration plan

## Current stack

| Layer                   | Owns                                                                          | Location                                 |
| ----------------------- | ----------------------------------------------------------------------------- | ---------------------------------------- |
| React + TypeScript      | UI, document state, dirty tracking, tab lifecycle, workspace orchestration    | `src/App.tsx`, `src/components/**/*.tsx` |
| TypeScript services     | Typed IPC contract, Git status interpretation, file search and path remapping | `src/services`                           |
| Vite                    | Development server, production assets; build requires strict type checking    | `vite.config.ts`, `tsconfig.json`        |
| Tauri Rust shell        | Window runtime, native folder authorization, command dispatch                 | `src-tauri/src`                          |
| Small native operations | Workspace path validation, filesystem I/O, native dialogs, fixed Git commands | `src-tauri/crates/ide-workspace`         |

### Where code goes

The line between the two languages is drawn by **what a piece of code is trusted with**, not by how complicated it is. An earlier version of this document said to use Rust only for Tauri glue and simple services, and to keep complex work in TypeScript. That is not what the project does, and it has not been for a long time: the Rust side is now over a hundred thousand lines across five crates, including the extension host, the capability sandbox, a content-addressed object store and the Local History engine. The rule below describes the code as it is, so that it can be followed rather than argued with.

**Rust owns** anything that:

- touches the operating system directly -- processes, pseudoconsoles, file handles, locks, sockets;
- enforces a boundary the renderer must not be able to talk its way past -- the workspace root, capability grants, extension trust, command validation;
- must survive the window -- child-process lifetime, durable writes, crash recovery;
- holds state shared by two Yavin processes, where correctness depends on a lock nobody can forget to take.

**TypeScript owns** the user interface, document and tab state, and the interpretation of what the native side reports: what a Git status means for the screen, which completion to show, how a diff is laid out. It is also where a feature's behaviour is decided when that decision is not a matter of trust.

The reason is not taste. Code on the renderer's side of the IPC can be reached by anything running in the webview, including an extension's webview; code that enforces a rule has to sit where the renderer cannot reach it. A capability check written in TypeScript is a suggestion.

Two practical consequences. A native command is added together with its argument validation and its entry in `capabilities/default.json` -- never one without the others. And a feature that wants a Node API does not get a sidecar: it either belongs in Rust or it belongs in the renderer. Add a Web Worker for expensive browser-safe computation when measured performance requires it.

## Completed conversion

- All React source is TSX; Vite configuration and shared services are TypeScript.
- Native calls have explicit command argument and response types. Errors propagate to the visible application error banner.
- Workspace data comes from the native shell. Browser preview has no fabricated files or successful saves.
- Save completion preserves dirty state when edits occur during the write. Rename/move/delete remap or remove descendant document paths.
- Quick open uses actual workspace files and full paths. Git parsing is TypeScript and supports NUL-delimited names and rename records.
- The active Cargo workspace contains the Tauri application and four crates: `ide-workspace`, `ide-localgit`, `ide-terminal-protocol` and `ide-plugin-host`. Unused editor/service dependencies and the opener plugin were removed.
- Tauri commands enforce the native-selected workspace boundary. The native folder dialog is the only operation that changes that boundary after initialization.
- Saves use a sibling temporary file followed by replacement, without first deleting the original. Copy rejects existing destinations, self-descendants, and symbolic links encountered during recursion.
- Production CSP is enabled; remote font requests have been removed. Window permissions remain local.
- TypeScript regression tests, native regression tests, formatting checks, and Windows CI provide repeatable checks.
- The eight title menus and command search share TypeScript command definitions. Editor undo/redo, clipboard actions, find/replace, selection, and navigation run in TypeScript. See [MENUS.md](MENUS.md) for scope and verification.

## Preserved historical work

The workspace has four member crates and no excluded ones: `ide-workspace`, `ide-localgit`, `ide-terminal-protocol` and `ide-plugin-host`. Five placeholders that were once excluded and kept for reference -- `ide-core`, `ide-config`, `ide-syntax`, `ide-lsp` and `ide-dap` -- were removed in #145, together with `ide-workspace/src/search.rs` and the `exclude` list that named them; `ide-core`'s real code is preserved in git history, which is where to look for it rather than in the tree. `ide-plugin-host` was itself one of those placeholders and was rebuilt in IDE-08 as the extension host (see [Extensions](#extensions)). `ide-terminal` was an empty PTY placeholder removed earlier, in TERMINAL-00; the terminal's contract crate is `ide-terminal-protocol` (see [Terminal](#terminal)).

The rule those exclusions existed to express still holds, and is now the rule for the four that remain: port useful behaviour into TypeScript when the feature that needs it is implemented, rather than reconnecting Rust logic because it is there.

## Remaining product and release work

1. Add language tooling (language servers, completion, diagnostics) to the Monaco editor; see [Editor](#editor). Existing inactive Rust buffers were never connected to the UI.
2. Implement debugging, AI, and extension services in TypeScript (language servers: see [Language servers](#language-servers-lsp-platform)). Keep any Rust process transport small and restrict process spawning to explicit user actions and validated arguments. The terminal follows this shape: `src-tauri/src/terminal.rs` opens a PTY per terminal, starts a detected shell (with a launch profile's arguments, environment and folder when one is given) and streams its output; xterm.js does the emulation in TypeScript. See [Terminal](#terminal) for what runs today and the contract it is moving to.
3. Add desktop end-to-end coverage for folder selection, CRUD, unsaved-close prompts, window controls, and failure recovery. Exercise nested Git repositories, UNC paths, read-only files, symlinks/junctions, and non-ASCII names on supported platforms.
4. Add conflict detection for open documents before enabling autosave. The watcher reports external changes (see [Filesystem events](#filesystem-events)) and the explorer follows them, but an open, dirty document is not yet told that its file changed on disk; the guarded save still refuses to overwrite it.
5. Measure large-workspace traversal and memory use. Native scans currently run synchronously and stop at a bounded depth; add incremental loading or background execution when needed.
6. Complete accessibility and responsive-layout review. Disable or implement remaining decorative controls. Configure installer signing, release automation, dependency/license auditing, and platform testing before a production release.

Workspace validation protects against ordinary path traversal and resolved symlink escapes. It is not an OS-level sandbox against another process concurrently replacing filesystem entries. Recursive copy can leave a partial destination if it encounters a later error; the error is reported. Installer execution, signing, and full desktop behavior require separate validation.

## Resource identity

A filesystem path is an input. `src/services/resource.ts` decides which resource it names and whether two paths name the same one.

**Ownership**

- The native side owns _physical_ identity, established once when a path enters the workspace: `WorkspaceManager::new`/`validate_path` canonicalise it, which follows symlinks and junctions, expands 8.3 short names and takes the on-disk case. The result crosses IPC through `clean_path_str`: `/` separators, no extended-length prefix.
- TypeScript owns _lexical_ identity: every comparison after that. This is pure string work with no filesystem access and no IPC, because the tree, the Git decorations and rename remapping compare paths synchronously many times per update.
- Whichever way a folder is opened -- the dialog, the recent list, the startup session -- the UI gets back the same cleaned canonical root (`workspace_for` in `src-tauri/src/lib.rs`). That root is exactly the tree's root node, never the spelling the folder arrived in.
- A path handed to a _process_ is a third form, separate from identity. A terminal's working directory goes through `process_cwd` (`src-tauri/src/terminal.rs`), which removes the extended-length prefix that `cmd.exe` refuses. The prefix is kept only where removing it would name a different folder (paths over MAX_PATH, trailing dots or spaces, device names).
- The filesystem owns facts about a resource (existence, `FileNode.is_dir`, size). The Git registry owns repository identity (`repoId`, `repositoryId`). Explorer rows, tabs and search results are views that refer to a resource; their ids are not resource ids.

**Canonical form** (`fileUri`, `fsPath`)

- `/` separators, and extended-length prefixes removed: `\\?\C:\a` is `C:/a`, `\\?\UNC\s\sh\a` is `//s/sh/a`. Device paths (`\\.\`) are refused.
- An uppercase drive letter. Other segments keep the case they were given.
- `.` and repeated separators removed. `..` resolved lexically; a `..` above the root is an error.
- No trailing separator except at a root: `C:/`, `/`, `//server/share`.
- A UNC path's server is the `authority` and its share is the root. `..` cannot climb above the share.
- A relative path needs an explicit base (`fileUri(path, base)`). Without one it throws `missing-base`. `C:foo` (drive-relative) is refused.
- `fsPath(uri)` is the string form used over IPC and in persisted state, the same form native already sends. `formatUri`/`parseUri` give RFC 8089 `file:` URIs with percent-encoding. Only the `file` scheme exists; `parseUri` refuses others with `unsupported-scheme`.

**Case.** A path shaped like Windows (a drive letter or a UNC share) compares case-insensitively; any other path compares exactly. This is decided from the path alone, so it needs no I/O and never changes between calls. macOS paths are therefore compared case-sensitively. That can only keep two spellings of one file apart; it never merges two real files. Folding uses JavaScript's default `toLowerCase`, not Windows' own case table, so exotic Unicode case pairs may compare differently from NTFS.

**Symlinks and junctions** are lexical identity: `ws/link/a.ts` and `ws/real/a.ts` are different resources even when the link points at `real`. The Explorer shows them as different entries, and Git tracks them as different paths. Physical resolution happens only in native `validate_path`, never during a comparison.

**Comparison.** `isEqual` compares `resourceId`s. `isAncestor` is strict and compares per segment, so `src` does not contain `src2`. `resolveWithin(folder, path)` refuses anything outside `folder` with `outside-folder`. Being outside is not an error in general, only when a folder's child was asked for. `containsPath`, `relativePath` and `samePathString` apply the same rules to paths that are already clean strings, for hot paths. `isWithin` and `remapPath` (`services/workspace.ts`), `getRelativePath` (explorer), the Git registry's path lookups, `relativeToRoot`, `resolveInRoot`, and the Source Control and Search relative paths all go through these.

**Folder keys are a separate rule.** `folderKey` (`services/paths.ts`) and native `normalise` (`src-tauri/src/paths.rs`) key the session and trust files. They lowercase on every platform, because that is how existing files were written. Both are tested against `src/services/folderKeys.fixtures.json`, so they cannot drift apart.

**Workspace folders.** `WorkspaceFolder`, `folderFor` and `relativeToFolders` take a list of folders; the innermost folder wins when folders nest. The window still opens one folder (`workspacePath` in `App.tsx`).

**Not yet on this model:** path-keyed maps and sets in `App.tsx`/`Sidebar.tsx`, inline joins and splits, and the Git `repositoryId` (`normalizeCommonDir`; persisted as `commonDirHint`). These are safe today only because each gets every path from native in one spelling.

**Invariants**

1. The Explorer never owns filesystem truth.
2. A resource id identifies a resource independently of any view's row, tab or node id, and those are never used as resource identity.
3. Repository identity stays owned by the Git registry.
4. Relative paths are resolved only against an explicit base.
5. Workspace-relative paths are derived for display, never used as identity.
6. Containment is decided per segment, never by string prefix.
7. Comparing resources performs no filesystem I/O. Physical resolution is a separate, explicit native step.
8. Serialization is deterministic: one resource, one `fsPath`, one `formatUri`.
9. Nothing assumes a single workspace root in the identity layer.

## Filesystem events

The watcher reports what happened to the filesystem under the open folder. It owns nothing else: the explorer, Git and (later) documents each decide what a change means to them.

**Where it lives.** `src-tauri/crates/ide-workspace/src/resource_events.rs`, an exception to TypeScript owning behavior. It has to sit next to the event source, for three reasons:

- A burst of thousands of raw events cannot be sent over IPC just to be merged on the other side.
- The two halves of a rename are recognisable only as adjacent notifications.
- Yavin's writes happen in native commands, which must register what they expect before touching the disk.

TypeScript receives typed, bounded batches (`src/services/resourceEvents.ts`).

**Pipeline**

```text
notify 9 (ReadDirectoryChangesW / inotify / FSEvents), recursive on the canonical root
  -> normalize   each OS event -> operations on paths cleaned by clean_path_str; .git internals dropped
  -> pair        a rename's old-name and new-name notifications -> one rename
  -> coalesce    the burst -> at most one change per resource, in order; bounded
  -> attribute   a change whose resulting disk state matches a Yavin operation's expectation
  -> emit        "resource-changes" { generation, root, changes, rescan }, only while the watch is live
```

**Contract.** Each change is one of the following. `operation` is present only when a Yavin operation accounts for the change.

| `kind`     | Fields                                  |
| ---------- | --------------------------------------- |
| `created`  | `path`, `operation?`                    |
| `modified` | `path`, `operation?`                    |
| `deleted`  | `path`, `operation?`                    |
| `renamed`  | `path` (new name), `from`, `operation?` |

`rescan` lists folders whose changes were not all observed. `watcher-status` { generation, root, state: `watching` or `failed`, message? } reports the watch's health; generation 0 means it never started. No file contents are ever sent.

**Filtering.** Only paths inside a `.git` directory are dropped. Git's machinery churns on every Git command, and `watcher::start_git_watcher` follows the parts of it that matter. `build`, `dist`, `target`, `node_modules` and `.cache` are ordinary folders to the watcher, since a folder with one of those names can hold hand-written source. Deciding what matters is each consumer's job:

- **The explorer** re-lists only loaded parents of changed paths (`directoriesToRefresh`). A build writing into a collapsed `target/` therefore re-lists nothing.
- **Git** is asked for status after any external change and applies its own ignore rules. During a long build that is at most one status per batch, alongside the panel's existing 5-second poll.

**Batching.** A burst ends after `SETTLE` (300 ms, the value the workspace watcher already used) without events, or after `MAX_BATCH_LATENCY` (1 s), whichever comes first. The cap means a build that never pauses is still reported.

**Coalescing.** Changes keep the order in which their paths first changed, never a map's order.

- A creation followed by writes is `created`.
- Repeated writes are one `modified`.
- A creation then a deletion cancels out.
- A deletion then a re-creation is `modified`.
- A rename of a file created in the same burst is a creation at the new name. This is an atomic save: the temporary file never surfaces.
- A rename followed by writes is the rename, then `modified`.
- Chained renames collapse into one. A rename back to the original name is `modified`.
- A rename onto a path replaces whatever was held for that path.
- A folder rename is one change, with nothing for its contents; consumers re-list if they need to.

**Rename pairing.**

- A pending old name pairs only with the next notification, and only if that is a new name. On Windows the two are consecutive records of one completion; on Linux they share an inotify cookie, and both cookies must match.
- Anything else arriving first means the pair is not trusted: the old name becomes `deleted` and the new name `created`. Unrelated files are never guessed to be a rename.
- At most one old name is pending at a time, and none outlives its batch.
- On Windows, a move between folders is reported as a removal plus a creation, and stays that way.

**Bounds and rescans.**

- Past `MAX_PENDING_CHANGES` (4096), a batch stops itemising. It reports `rescan` of the deepest folder containing everything it saw: a build flooding `target/debug` becomes a rescan of `target/debug`.
- A batch keeps at most 16 rescan scopes before collapsing them into the root.
- notify 9 reports lost notifications (`ReadDirectoryChangesW` discarding its buffer) as a rescan. notify 8 dropped them silently, which is why the version is pinned to `=9.0.0-rc.5`.
- An error from the watch, or the root being removed, produces a rescan of the root and a `failed` status.
- A consumer re-reads each `rescan` scope. For the explorer, that means every loaded folder inside the scope, plus the scope's parent.

**Generations.** Every watch gets a process-wide increasing generation.

- Starting a watch first stops the previous one.
- Dropping a watch clears its live flag under the same lock every emission takes. Nothing from it is delivered afterwards, and a burst it was still collecting is discarded.
- The UI's `createWatchTracker` also applies a batch only if it is for the open folder (compared as a resource) and from the newest generation seen.
- The window opens one folder, so there is one watch. The contract names its root so that several can coexist.

**Yavin's own writes** are credited to the operation that made them (see [File operations](#file-operations)). The explorer skips credited changes, since each operation re-lists what it changed.

**Invariants**

1. The watcher reports filesystem changes; it does not own explorer, Git, document or index state.
2. Every watcher path is cleaned exactly as every other native path (`clean_path_str`). Identity beyond that is `resource.ts`.
3. Consumers decide visibility. The watcher hides nothing but `.git` internals.
4. A stale generation never updates current state.
5. Rename pairing is bounded, and nothing pending outlives its batch.
6. An unpaired rename degrades to a deletion and a creation.
7. Lost notifications, overflow and failure produce an explicit rescan, and `failed` where the watch is down.
8. Rescans are scoped to the smallest folder known to cover what was missed.
9. Yavin's writes are attributed to their operation by the state they leave, never by timing.
10. A failed or expired operation cannot account for any change.
11. Watcher state is bounded: one pending rename, 4096 changes and 16 rescan scopes per batch, and 256 operations of at most 64 expectations each.
12. Replacing or closing a watch invalidates it and discards its pending burst.
13. Events carry resource paths, never contents, and ordinary events cost no file reads.
14. Changes reach the UI only through the typed `resource-changes` and `watcher-status` contract.

## File operations

One logical action -- a save, a create, a copy, a Git switch -- is one **operation** (`src-tauri/crates/ide-workspace/src/operations.rs`), however many filesystem effects it has. The command begins it, registers every effect it will have as an `Expectation` **before** touching the disk, runs, and completes it or fails it with its result. Dropping the guard without either (an early return, a panic) fails it. When the watcher reports a batch, `ExpectedWrites::attribute` credits each change to the newest operation whose expectation the disk, read at that moment, satisfies. Consumers only ever see the resulting `operation` id on a change; expectations never cross the event boundary.

| Operation     | Command                                                               | Registers before acting                                                                                                                   |
| ------------- | --------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| Save          | `write_file_guarded`                                                  | the temporary file (`Transient`: gone, or holding exactly the bytes), the target (`Content`: exactly the bytes), any folders it must make |
| Create file   | `create_file`                                                         | every missing ancestor folder (`Directory`), the file (empty `Content`)                                                                   |
| Create file   | `create_file_with_content` (Save As, recreating a deleted file)       | every missing ancestor folder, the file (`Content`: exactly the bytes); refused if anything is there                                      |
| Create folder | `create_directory`                                                    | every missing ancestor folder, and the folder itself (`Directory`)                                                                        |
| Rename        | `rename_path`                                                         | old name `Absent` (`Present` for a case-only rename), new name `Present`                                                                  |
| Delete        | `delete_path`                                                         | `Absent`                                                                                                                                  |
| Copy          | `copy_path`, `duplicate_path`                                         | the destination `CopyOf` its source, plus missing ancestors for `copy_path`                                                               |
| Git           | `git_exec` for commands that write the working tree; `git_clone_repo` | the working tree `GitClean`                                                                                                               |

**What each expectation accepts.** Every check reads the disk when the change is reported, and a file is read only when a size already matches:

- **`Content`, `Transient`, `Directory`, `Present`:** the exact path, in that state.
- **`Absent`:** the path, and deletions below it (a folder's contents go with it).
- **`CopyOf(source)`:** the destination, and anything created or written below it, only if it holds exactly what the matching path under `source` holds. Also accepted: a `modified` report for a folder at or under `source`, because reading a folder to copy it updates its access time. Deletions are never accepted.
- **`GitClean`:** paths in the working tree that `git status` reports as exactly what the index holds. The check runs once per batch per tree, in chunks of 100 literal pathspecs, without optional locks and with the repository's `core.fsmonitor` hook disabled. Anything modified, untracked, ignored or conflicted is not accepted, and neither is anything inside a folder Git lists as a whole.
- **Folder reports.** Adding, removing or renaming an entry changes its folder's modification time, which Windows reports as a change to the folder. A `modified` folder is credited to an operation that changed an entry directly inside it, while that entry is as the operation left it.

**Git.** Only commands that write the working tree become operations:

- `switch`, `pull`, `merge`, `rebase`, `cherry-pick`, `revert`
- `stash` (bare, `push`, `pop` or `apply`)
- `restore --worktree`
- `rm` and `apply` without `--cached`
- `reset --hard`, `--merge` or `--keep`

Of these, `restore --worktree` and `reset --hard`/`--merge`/`--keep` are defensive: the argv allow-list currently permits only `restore --staged` and `reset --soft`, so they never run today. Discarding a file and accepting one side of a conflict do not run Git at all -- they write the file through the editor's save path, and are credited as a Save.

`add` and `commit` are deliberately excluded. `add` makes the index match the working tree, so an external edit that `add` then staged would look exactly like a checkout Git wrote. A Git command that exits non-zero, including a merge stopped by conflicts, fails its operation.

**Lifecycle and bounds.**

- A failed operation is removed at once.
- A completed one is removed 10 s after it finished.
- A started one that never finishes is removed after 30 min, long enough for a slow clone or pull.
- At most 256 operations are held; the oldest completed ones are evicted first. Evicting a still-running one is logged, because its changes will then look external.
- An operation registers at most 64 expectations. A tree (a copy, a checkout) is one expectation, not one per file.
- Timing only frees memory. It never decides attribution.

**Invariants**

1. Every filesystem effect of one logical action is registered to one operation before the effect happens.
2. A change is credited only when the observed disk state is what the operation said it would leave. There is no path- or time-based suppression.
3. An external change is reported as external even while an operation on the same path is running.
4. A failed or abandoned operation accounts for nothing from the moment it fails.
5. Of two operations that could account for a change, the newer is credited.
6. Operations and expectations are bounded, and completed operations expire deterministically.
7. Attribution grants nothing: every operation is still validated by its command, and the event contract is unchanged.

## Recovery and persistence safety

A crash in the middle of one of Yavin's file operations must never cost the user data, and recovery must never overwrite a change it cannot prove is its own. Yavin records what each operation is about to do before it does it, and the next start settles what a crash interrupted, acting only where the disk proves an action safe.

**Ownership**

| Owner                                         | Owns                                                                  |
| --------------------------------------------- | --------------------------------------------------------------------- |
| Operation system (`operations.rs`, Module 03) | logical operation identity; attribution of watcher changes            |
| Intent log (`recovery.rs`, `IntentLog`)       | the durable record of what an operation in flight will change         |
| Recovery manager (`recovery.rs`, `recover`)   | startup decisions about interrupted operations                        |
| Durable persistence (`durable.rs`)            | crash-safe writes, versioned reads, backups, sweeping temporary files |
| Session manager (`session.rs`)                | the session file                                                      |
| The filesystem                                | the actual state, which every decision is checked against             |

**Lifecycle.** `lib.rs::expecting` runs every file command, and `git_exec` and `git_clone_repo` follow the same order:

```text
begin (Module 03) -> expect every effect -> record the intent durably -> mutate the disk -> finish -> close the intent
```

- If the intent cannot be recorded, the operation is **refused** before anything touches the disk. This covers an unusable recovery folder, a failed write, and more than 256 operations in flight.
- A normal ending, successful or failed, **closes** the intent: its record is removed. The live process knows the outcome and has already reported it.
- An intent dropped without being closed, which is what a panic does, **keeps** its record. The next start inspects it like a crash.

**Where records live.**

```text
<app local data>/recovery/instances/<pid>-<start ms>/owner.lock     locked by its live process (std File::try_lock)
<app local data>/recovery/instances/<pid>-<start ms>/op-<id>.json   one record per operation in flight
<app local data>/recovery/unresolved/<instance>-<op>.json          what recovery could not settle, until dismissed
```

**Record format.** Each record (`version: 1`) contains `instance`, `operation`, `kind`, `startedAt`, `hash: "xxh3-128"`, and `effects[]`. Every effect is a `{path, pre, post, role}`, where `pre` and `post` are one of:

- `absent`
- `file {size, hash}`
- `directory`
- `present`
- `tree {entries}`
- `copyOf {source}`
- `unknown`

Records never contain file contents: only paths, kinds, sizes and hashes. The hash is xxh3-128 because it is stable across builds, which std's `DefaultHasher` (used by Module 03's in-memory matching) is not.

What each operation records:

| Operation             | Records                                                                                                                                   |
| --------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| Save                  | the target's exact bytes before (read from disk) and after; its temporary file absent before and holding the new bytes after; new folders |
| Create file or folder | missing ancestors and the target, absent before                                                                                           |
| Rename                | the old name before and after (absent, or still present for a case-only rename); the new name absent before and present after             |
| Delete                | the target's kind before, with the entry count for a folder, and absent after                                                             |
| Copy                  | the destination absent before, and after a copy of its source                                                                             |
| Git                   | the working tree root, whose state is unknown                                                                                             |
| Clone                 | the destination absent before and present after                                                                                           |

**Crash points.**

| The process dies…                                   | What is left                       | Next start                                 |
| --------------------------------------------------- | ---------------------------------- | ------------------------------------------ |
| before or while writing the record                  | nothing, or a stale `.yavin-tmp`   | nothing to do; the temporary file is swept |
| after the record, before the disk changes           | the record; disk in its pre state  | not applied: finalized                     |
| while changing the disk                             | the record; disk partly changed    | settled by the table below                 |
| after the disk change, before the record is removed | the record; disk in its post state | completed: finalized                       |
| after the record is removed                         | nothing                            | clean                                      |

**Recovery state machine.** A record's owner process ended without closing it, and at the next start the record is settled into exactly one outcome:

- **Finalized** (the record is removed): `completed`, `notApplied`, `rolledForward`, `rolledBack`.
- **Unresolved** (moved to `unresolved/` until dismissed): `conflict`, `partial`, `interrupted`, `corrupt`.

**Decision matrix.** Recovery compares every effect with the disk as it is now and judges the whole operation, never one path at a time:

| Found                                               | Outcome      | Action                               |
| --------------------------------------------------- | ------------ | ------------------------------------ |
| every path in its post state                        | `completed`  | none                                 |
| every path in its pre state                         | `notApplied` | none                                 |
| some paths pre, some post                           | `partial`    | reported; nothing touched            |
| a delete or copy in neither state (half done)       | `partial`    | reported; nothing touched            |
| any other path in neither state                     | `conflict`   | reported; nothing touched            |
| a record that cannot be read, or from a newer Yavin | `corrupt`    | backed up, reported; nothing touched |

**Saves** are the one operation recovery can finish or undo. Here P is the target (h0 its bytes before, h1 after) and T is its temporary file:

| P       | T                          | Outcome and action                                                     |
| ------- | -------------------------- | ---------------------------------------------------------------------- |
| h1      | anything                   | `completed`; T removed                                                 |
| h0      | exactly h1                 | `rolledForward`: P re-checked, then T renamed onto P                   |
| h0      | absent                     | `notApplied`                                                           |
| h0      | other bytes (half written) | `rolledBack`: T removed                                                |
| neither | exactly h1                 | `conflict`: P untouched, and **T kept**, since it holds the saved text |
| neither | absent or other bytes      | `conflict`: P untouched                                                |

**Git** is judged by its lock file. If `.git/index.lock` remains, the result is `interrupted`, reported with the lock's path; otherwise `completed`. A clone's destination is `notApplied` if it is absent, and a `partial` that is never deleted if it exists.

**Startup.** The `setup` hook in `lib.rs` runs before any window can start an operation:

1. It opens this process's intent log.
2. It runs `recover(root, own instance)`. For every other instance folder whose `owner.lock` can be locked (its process is gone), each record is read and settled. Folders still locked belong to another running Yavin and are skipped.
3. It sweeps stale temporary files, and prunes backups of the session and trust files.

The cost follows the number of interrupted operations, never the size of a project: recovery hashes only files that records name. `recovery_report` gives the UI what was done and what is unresolved. The UI logs each item to Output › Recovery and raises one banner if anything is unresolved. The command "Dismiss Recovery Items" calls `recovery_dismiss`, which is the only way anything leaves `unresolved/`.

**Durable writes** (`durable::write_durably`, also behind `config::write_atomically` for the session and trust files):

1. Write a unique sibling temporary file (`.<name>.<pid>-<seq>.yavin-tmp`).
2. Flush it to disk with `sync_all`.
3. Rename it over the target. On Windows this is `MoveFileEx` with replace, which is atomic on one volume.
4. On Unix, also flush the folder. The standard library cannot flush a folder on Windows.

On failure the temporary file is removed and the old file is left untouched. The project save (`atomic_write_file_via`) now closes its temporary file before removing it on failure; Windows refuses to delete an open file, so failed writes used to leave it behind.

**Formats and versions.** A file is read with `durable::read_versioned`: the version is read, then validated, then migrated.

- **A missing version** means the legacy format (version 0), which is read as it stands.
- **A file that does not parse, or has an unreadable version,** is moved aside to `<file>.corrupt-<ms>.bak`. A torn line in the trust file counts: the whole file is set aside, never rewritten without the line.
- **A newer version** is moved aside to `<file>.v<N>-<ms>.bak`, untouched, and never reinterpreted.
- In both cases the run starts fresh: an empty session, or nothing trusted.

| File                                  | Version marker                 | Current |
| ------------------------------------- | ------------------------------ | ------- |
| `session.json`                        | top-level `"version"`          | 1       |
| `trusted-folders.txt`                 | first line `# yavin-trust <N>` | 1       |
| recovery records and unresolved items | top-level `"version"`          | 1       |

**Storage limits.** All cleanup is bounded to one pass over Yavin's own folders, tolerates failure, and never touches project folders. Temporary files in projects are handled only through records.

| Category                             | Limit                                                                  | Cleanup                                    |
| ------------------------------------ | ---------------------------------------------------------------------- | ------------------------------------------ |
| Live records                         | 256 per process; a new operation is refused past that                  | removed when their operation ends          |
| Unresolved items                     | no cap, and never deleted automatically; a warning is logged past 1000 | explicit dismiss only                      |
| Dead instance folders                | —                                                                      | removed at startup once settled            |
| Backups (`.corrupt-*`, `.v*`)        | the newest 5 per file, plus any younger than 30 days                   | startup, and on each new backup            |
| Stale `*.yavin-tmp` in Yavin folders | older than 1 hour                                                      | startup; this process's own at normal exit |

**Invariants**

1. Recovery never overwrites a resource whose current state cannot be proven compatible with the recorded recovery state.
2. Every operation that changes the disk is durably recorded before it does, or it does not happen.
3. The existence of a record is never taken as proof that anything should be replayed. Only a save whose target is still exactly its pre-save bytes, and whose temporary file holds exactly the new bytes, is finished.
4. An operation is settled as a whole, never one path at a time.
5. Unresolved items and the evidence they name, such as a kept temporary file, are never deleted automatically.
6. Another running Yavin's records are never recovered: its instance lock is held.
7. Persisted formats are versioned. Unreadable and newer files are moved aside, never overwritten or reinterpreted.
8. A failed save of the session or trust file leaves the previous complete file.
9. Recovery reads only what records name. Its cost follows interrupted operations, not project size.

## Document model

The Document Model (`src/services/documents.ts`) owns what is open in memory; the filesystem owns what is on disk. It is not a second filesystem: it never lists, watches or writes anything itself, and every write it asks for is a Module 03 operation with a Module 04 intent.

```text
Filesystem ──read──> ResourceUri (Module 01) ──> Document Service ──> Document
     ^                                                 │                 │
     │                    resource-changes (Module 02) │                 v
     └──── write_file_guarded / create_file_with_content (Modules 03, 04) ── Editor, future LSP, index, AI
```

| Owner            | Owns                                                                                |
| ---------------- | ----------------------------------------------------------------------------------- |
| Filesystem       | disk truth                                                                          |
| Resource service | resource identity (`resource.ts`)                                                   |
| Document service | in-memory document truth: content, version, dirty, encoding, line endings, language |
| Editor           | presentation and edit interaction, including its undo stack (Monaco)                |
| Git              | repository status                                                                   |
| LSP, index, AI   | language state, the searchable project, runs and ChangeSets -- none yet             |

**A document** has an id, a `uri` and `path` (none for an untitled one), a `key` the editor uses (the path for a file, the id otherwise), a `source`, its `text` (always `\n`, no byte order mark), a `version`, derived `dirty`, `encoding` (`utf8` or `utf8bom`), `lineEnding` (`lf` or `crlf`), `languageId` (`language.ts`, from the name, VS Code's ids), its `base` (the exact disk text it was loaded from or last saved as, with a fingerprint), what happened to the file underneath it (`external`), its save activity, and whether the file is marked read-only on disk (`readOnly`, read on open and reload through the optional `DocumentIO.readOnly`, the native `is_read_only`; a failure to find out counts as writable, never as a reason not to open).

**Sources.** A union, so contradictory flags cannot exist:

- **Disk:** a workspace file. Its id is the Module 01 `ResourceId`, so every spelling of the path -- slashes, case on Windows, `\\?\`, a `file:` URI, a path relative to the workspace -- is one document, and concurrent opens share one read.
- **Untitled:** `untitled:N`, no path. Edited in memory; Save As writes it (`create_file_with_content`, or a guarded replace of a file the dialog confirmed replacing) and it becomes a Disk document (`sourceChanged`). Not kept across restarts: there is no hot exit.
- **Proposed:** `proposed:N`, content Yavin proposes for a file, beside that file's own document. It records the file it was made against (`baseHash`, or none for a new file) and reports its own `proposedHash`. It is never saved: `save` refuses it, and accepting it belongs to ChangeSets (Module 13). It goes **stale** when a check (`isStale`, or a watcher change to its file) finds the file is no longer its base.

**Versions.** Every content change, including a reload, makes a new version; versions are never reused and are never times or hashes. `dirty` is derived: a document is clean when its version is the persisted one or its text is the persisted text.

**Encoding and line endings.** Files are read as UTF-8 (`read_file_content`); a binary file (a NUL in the first 8 KB), a file over 10 MB or invalid UTF-8 fails to open and is not touched. A byte order mark is removed from the text and written back on save. Line endings become `\n` in memory -- what the editor's models use -- and the file's own style is written back, so opening and saving a CRLF file never rewrites it. A file mixing both gets the style most of its lines use.

**States.** `documentStatus` derives exactly one from the parts, so "saving" is never "clean" and a conflict is exactly "the disk changed under unsaved edits":

| Status              | When                                                                                                                                                              |
| ------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `neverSaved`        | untitled                                                                                                                                                          |
| `clean`             | a file, in step with the disk, no unsaved edits                                                                                                                   |
| `dirty`             | unsaved edits                                                                                                                                                     |
| `saving`            | a save is on its way                                                                                                                                              |
| `saveFailed`        | the last save failed and the edits are still unsaved                                                                                                              |
| `externallyChanged` | the file was deleted or cannot be read, or its conflict's edits were undone (Revert File takes the disk version); a changed file with no edits is simply reloaded |
| `conflicted`        | the file changed on disk while the document had unsaved edits                                                                                                     |
| `proposed`, `stale` | a proposal; stale once its file is not its base                                                                                                                   |

```text
open ──> clean ──edit──> dirty ──save──> saving ──ok──> clean (if nothing was typed meanwhile, else dirty)
                           ^                 └──fail──> saveFailed (disk unchanged) | conflicted (disk changed)
disk change: clean ──> reloaded (new version)      dirty ──> conflicted ──Revert File──> clean (disk version)
                                                                         └─Keep My Version──> dirty (next save replaces)
file deleted ──> externallyChanged, dirty ──save──> recreated (exclusive create)
                                           └─a different file appears──> conflicted (never reloaded)
```

**Save pipeline.**

```text
Document.save()
  -> capture version v, text, and the base (exact disk text)
  -> write_file_guarded(path, expected = { fingerprint: SHA-256 of the base }, content = encode(text))
       -> holds the file open, reads it through that handle, and refuses unless its bytes
          hash to the fingerprint (the base itself never crosses the IPC; the applier of a
          workspace edit sends `{ text }` instead, and that is compared character for character)
       -> Module 03 operation: begin, expect temporary file and target
       -> Module 04 intent recorded durably (refused if it cannot be)
       -> temporary file, flush, rename
       -> finish; returns the operation id
  -> base = what was written; persisted = (v, text); clean only if nothing was typed since v
```

A failed write leaves the document dirty and the disk untouched. The failure is followed by one check of the disk: if the file is no longer the base, the document is in conflict.

**Save race.** A save captures the version it writes. On completion, only that version is marked persisted, so an edit typed while it was in flight keeps the document dirty. The next save is guarded on what the first one wrote. A second save while one is in flight starts no second write.

**External changes.** Every `resource-changes` batch is handed to `applyResourceChanges`:

- A change credited to one of the document's own saves (by the operation id the save returned) needs nothing. Because the watcher can report a write before the save's reply arrives, a change reported while a save is in flight is held until the save ends, then compared with the operations the save turned out to be.
- Anything else -- another program, Git, another Yavin operation, a rescan after lost notifications -- is checked by reading the file and comparing it with the base, exactly:
  - the same text, such as a touch, is nothing;
  - a document without unsaved edits is reloaded, which is a new version and a `reloaded` event;
  - a document with unsaved edits enters conflict, keeping both texts and writing nothing.
- A deleted file keeps its document, marked deleted. Its text is now held nowhere but memory, so it is dirty: closing asks, and a different file appearing there -- reported, or found when the exclusive create of a save fails -- is a conflict, never a reload. Saving recreates it exclusively; the same text coming back puts it in step again. An external rename away is a deletion.
- Checks are ordered by a counter, so a slow earlier read never overwrites a later one, and one still reading when its document closes changes nothing. Nothing uses timers.

After a Git command, `revalidate` checks every open file the same way.

**Reload.** `reload` reads the file, then replaces the text, the encoding and line-ending metadata and the base; it advances the version and clears both the external change and dirty. It refuses a dirty document unless the user chose to discard its edits (Revert File asks first). If an edit is typed while it reads, and the edits were not given up, the edit is kept.

**Events.** Typed and scoped to the service (`subscribe`): `opened`, `changed`, `saving`, `saved`, `saveFailed`, `externallyChanged`, `conflict`, `reloaded`, `sourceChanged` (Save As, or a rename by Yavin), and `closed`. There is no global bus. The window uses `sourceChanged` to move a tab and its undo history, and `conflict` to say so once.

**Lifecycle.**

- `close` refuses a document that is being saved, and a dirty one unless the user chose to discard it (the existing confirmation).
- `reset` (changing workspace, Close All) drops everything; opens still loading stay dropped.
- A rename by Yavin moves the documents under it (`moved`), and a delete by Yavin closes them (`removed`).
- Reopening reads the file again as a new document.

**Session.** Unchanged: `session.json` keeps the open files' paths. A reopened file's source is Disk and its language comes from its name, so nothing more is stored. Untitled documents are not written to the session.

**The editor.** The editor is a view of documents; see [Editor](#editor).

**Performance.** An edit is one string comparison with the persisted text and a version increment; nothing is hashed per keystroke. A disk document holds its base text (which the guarded save needs anyway), so an external change is one read and one comparison. Fingerprints are computed only on load, save and reload.

**Invariants**

1. One canonical `ResourceUri` corresponds to at most one live disk-backed document.
2. The Document Model owns in-memory content; the filesystem owns disk state.
3. A document is clean only when its current in-memory version is known to be persisted.
4. Completion of an older save never marks a newer document version clean.
5. Yavin never silently overwrites an externally modified disk resource when local edits could be lost.
6. Proposed content never silently overwrites its base resource.
7. A document's version increases monotonically with content changes.
8. All disk mutations continue to use the Module 03/04 operation and recovery infrastructure.
9. A file's encoding and line endings survive opening, editing and saving it.

## Editor

The editor is Monaco (`monaco-editor` 0.57.0, pinned), a view and controller over the Document Model, never a second document store. **Monaco is an editor implementation, not the source of truth for Yavin documents.**

```text
DocumentService ── Document (text, version, persistence state)
      │  changed / reloaded / saving / sourceChanged / closed
      v                                            ^
EditorModelBridge (services/editorModelBridge.ts)  │ documents.edit(key, model.getValue())
      │  one EditorModel per open document         │
      v                                            │
Monaco TextModel (editor/monacoHost.ts) ── content change listener
      │  setModel / saveViewState / restoreViewState
      v
Monaco editor (components/layout/CodeEditor.tsx) ── EditorViews (view state, focus)
```

| Owner            | Owns                                                                                                  |
| ---------------- | ----------------------------------------------------------------------------------------------------- |
| Document         | content, version, dirty, save state, disk identity, external change, encoding, line endings, language |
| Monaco TextModel | the editing buffer, undo/redo stack, tokenization, decorations                                        |
| Monaco editor    | cursor, selections, scroll, folding, find widget, IME, layout, focus                                  |
| EditorViews      | each document's saved Monaco view state while it is not shown, and whether its editor had focus       |
| Tab              | which document (its key), its place in the strip; title and markers are read from the document        |

**Loading.** `EditorArea` loads `CodeEditor` lazily, so Monaco is a separate chunk fetched when the first document is shown. `editor/monaco.ts` imports Monaco's editor API with an explicit list of contributions and Monarch tokenizers rather than `editor.main`, which would also bring the TypeScript, CSS, HTML and JSON language services and an LSP client. There is one Monaco editor instance for the editor area; switching tabs swaps its model.

**Model identity.** `createEditorModelBridge(documents, host, naming)` keeps one `EditorModel` per open document, keyed by the `Document` object, not by path: a rename or Save As changes the key and the path but keeps the same model, so its undo stack and decorations survive. **Every open document has at most one canonical Monaco TextModel.** Its URI is built from the document's `ResourceUri` (`monacoUri`: the scheme, authority and path of the canonical URI); an untitled or proposed document gets `untitled:` or `proposed:` from its id. The URI is chosen when the model is created and kept after a rename. If a later document asks for a URI a live model still holds (a renamed model and a newly opened file with its old name), the new model gets the same URI with `?instance=n`. Models use LF line endings: the Document Model keeps text in `\n`, and the file's own style is restored on save.

**Synchronization.** Two paths, neither using a timer:

- **User input:** Monaco's content listener calls `documents.edit(key, model.getValue())` and records the returned version as `synced`. The bridge sets `pushing` while it does, so the document's `changed` event for that version writes nothing back.
- **Anything else** (a reload, Revert File, Keep My Version, replace in files): the bridge sees a version that is not `synced` and calls `applyExternal(doc.text)`. That replaces only the changed span (`changedSpan`: the common prefix and suffix are kept) with `pushEditOperations`, as one undoable step, under the `applying` flag so the content listener does not send it back. Cursors outside the span stay where they are.

External changes therefore follow the Document Model's rules unchanged: a clean document is reloaded and its model updated; a dirty one enters conflict and its model keeps the user's text until **Revert File** or **Keep My Version**. Watcher events never reach the editor directly:

```text
Filesystem -> resource-changes (Module 02) -> DocumentService.applyResourceChanges -> Document -> bridge -> TextModel
```

**Undo and redo** are Monaco's own, per model. Dirty state is never decided by the undo stack: it is `DocumentService`'s comparison of the current text with the persisted text, so undoing back to the saved text makes the document clean again. On the `saving` event the bridge pushes an undo stop, so one undo never merges what was typed before a save with what was typed after it. An external change is one undo step.

**View state.** When the editor leaves a document, `CodeEditor` stores `saveViewState()` (cursor, selections, scroll, folding) in `EditorViews` under the document's key; showing it again restores it. `EditorViews.rename` moves the entry with a rename or Save As, and `forget` drops it when the document closes.

**Saving** goes through the window's commands. Ctrl+S calls `DocumentService.save`, which is one Module 03 operation with its Module 04 intent. Save As goes through `save_file_dialog` and then `DocumentService.saveAs`, and keeps the model. Monaco never writes a file.

**Languages** are mapped from the Document Model's language id (`monacoLanguage` in `editor/monacoHost.ts`): TypeScript and TSX to `typescript`, JavaScript and JSX to `javascript`, TOML, ignore files and properties to `ini`, shell scripts to `shell`, C and C++ to `cpp`, the rest by name, otherwise `plaintext`. A rename that changes the extension changes the model's language. JSON is registered as its own id and coloured with the JavaScript tokenizer: Monaco's JSON language feature starts a language service and needs contributions this build leaves out. Completion, hover, signature help and the rest come from language servers ([Language servers](#language-servers-lsp-platform)); with none for a document, nothing pretends to be one.

**Settings and themes.** `editor/editorSettings.ts` is the one place editor options are made (`editorOptions(settings, view)`), from the editor's settings (IDE-03, see "Settings": font, size, tabs, line numbers, word wrap, theme, zoom, as they resolve for the workspace) over `DEFAULT_EDITOR_SETTINGS`, plus read-only state and the minimap's look. That one is changed from the minimap's right-click menu or View › Minimap and remembered on this computer (`services/minimapPreferences.ts`: browser storage, validated field by field, failures ignored). The editor's own right-click menu is Monaco's editing menu with Command Palette added last. The themes `yavin-dark` and `yavin-light` are defined in `editor/monaco.ts`.

**Decorations.** `bridge.setDecorations(key, owner, decorations)` replaces one owner's decorations on one document (offset ranges, a class name, whole-line, a plain-text hover); other owners' are untouched. They live on the model, so they follow renames. Hover text is never treated as HTML or as a trusted link.

**Read-only and proposals.** `readOnly` is an editor option. A file read-only on disk opens read-only, with a notice saying so and **Edit Anyway**, which lasts while the document is open (the window's choice, not the document's: the disk fact stays `readOnly`). Saving is still what decides whether a write is refused. A proposed document is a model like any other; saving it is refused by the Document Model, not by the editor.

**Failure.** `EditorBoundary` contains a failure of the editor to its area: the tabs, menus and Save keep working, and unsaved documents stay open. Monaco failing to start is retried by starting it again (a fresh lazy component per attempt). Code that failed to load cannot be retried in the same page -- the browser keeps the failed module -- so it offers to reload the window, after saving.

**Status bar.** The cursor position, the selection and the document's indentation reach the status bar through `services/cursorStatus.ts`, a store of their own: only the few items that show them redraw on a keystroke, never the window. Clicking the position opens Go to Line.

**Tabs.** A tab's context menu closes it, the others, those to its right, the saved ones or all, copies its path and reveals it. Closing several asks once, naming the file when there is one. Closing the tab in front brings its neighbour forward. Reopen Closed Editor (Ctrl+Shift+T) brings back the files closed in this folder, latest first.

**Diff editor.** `createDiffView(container, {original, modified})` shows an original text (an in-memory `yavin-original:` model, not editable) beside a document's model. Disposing the view disposes only the original; the document's model stays. It is the foundation for Git and ChangeSet diffs; nothing in the UI opens one yet.

**Workers.** Only `editor.worker` is used (link and diff computation). It is imported with Vite's `?worker`, so it is emitted as a same-origin script under `assets/` and allowed by the CSP (`script-src 'self'`) in the development server, the production build and the packaged app. No worker is loaded from a CDN, a blob or a data URL.

**Security.** Document text is only ever given to Monaco as model text, so it is rendered as text: markup in a file is never run. Decoration hovers are plain text.

**Markdown preview.** A Markdown document can be shown as its editor, its preview (`MarkdownPreview.tsx`) or both side by side: **Edit | Preview | Split** in the tab bar, View › Toggle Markdown Preview (Ctrl+Shift+V) and Open Markdown Preview to the Side. The mode is the window's, per document; in preview the editor stays mounted, hidden, so its view state and undo are kept.

```text
DocumentService -> Document -> marked (GFM + footnotes) -> DOMPurify -> preview
                                                                          | links, images, "Open in Editor"
                                                                          v
                                                          the window -> the same services as the editor
```

The preview reads the Document Model like the editor and subscribes to its one document, so it follows typing, reloads and Save As; a document over 200 KB is re-rendered after a pause in typing. It never reads or writes a file itself. It is the one place a file's markup is parsed, and it is parsed as data:

- `marked` (GitHub-flavoured, with footnotes from `services/markdownFootnotes.ts`) makes HTML, which DOMPurify sanitizes -- no scripts, event handlers, frames, forms, style elements or attributes, or `javascript:` links -- and the CSP refuses inline and remote scripts besides.
- **Images.** A path resolves against the document's own folder (`resolveMarkdownLink`) and is read through `read_image_file`: workspace files only, image extensions only, at most 20 MB, returned as raw bytes and shown as a `data:` URL (which is all the CSP allows; SVG in an `<img>` runs no script). An image that cannot be read says why; one from the web is not loaded (privacy, and the CSP), with a button that opens it in the browser. A shown image enlarges on click.
- **Links.** The preview never navigates. `#heading` scrolls it (headings get GitHub's ids, and a hover anchor), a relative or absolute path opens that file in an editor (the workspace boundary applies as always), `https` opens the system browser through `open_external_url`, and any other scheme is ignored.
- **Code blocks** have a language label, Copy (with "Copied"), Open in Editor (a new untitled document in that language) and numbered lines, and are coloured by Monaco's own tokenizers and theme (`monaco.editor.colorize`, which escapes what it is given).
- **Outline**: every heading, the one being read marked, a click scrolls to it, a level collapses. **Find** (Ctrl+F in the preview, or Edit › Find while the preview replaces the editor): matches highlighted with the CSS Custom Highlight API, a count, next/previous, match case.
- Not yet (later milestones): Mermaid, math, scroll sync, clickable task boxes, Git views, AI actions.

**Keyboard.** Monaco handles its own keys first, clipboard keys included (so copying with nothing selected copies the line). The window's editing shortcuts act on the editor only while it has the keyboard; elsewhere the key is the focused control's, so Ctrl+A in the Explorer never selects the editor's text. A dialog dismissed with Escape returns focus to what had it.

**Focus.** Showing a document (a tab opened or switched to) focuses its editor. A document that only changed key (renamed in the Explorer, or saved under a new name) keeps focus where it was: its editor takes focus back only if it had it (`EditorViews.takeFocus`). The decision is made once per key, because React StrictMode runs effects twice in development.

**Cleanup.** The bridge counts holders (`retain`/`release`). A model is disposed when its document closes and nothing holds it, or when the last holder releases a closed document; `reset` (changing workspace, Close All) disposes all of them. Unmounting the editor releases its model and disposes the Monaco instance. The bridge itself is disposed on `pagehide`.

**Test hooks.** `window.__yavinEditor` and `window.__yavinMonaco` exist only when `TEST_HOOKS` is on (`import.meta.env.DEV`, or a build with `VITE_TEST_HOOKS=1`); a release build contains neither.

**Large files.** The limit is the native 10 MB (`MAX_EDITOR_FILE_SIZE`). Monaco renders only the viewport, so a keystroke no longer costs more in a larger file. Measured by the UI tests on the development machine:

| File   | Open and paint | Keystroke to paint | Same keystroke, plain textarea |
| ------ | -------------- | ------------------ | ------------------------------ |
| 1 MB   | 484 ms         | 16 ms              | 34 ms                          |
| 5 MB   | 601 ms         | 17 ms              | 217 ms                         |
| 9.5 MB | 686 ms         | 17 ms              | 387 ms                         |

A tab switch measured inside the page takes about 90-160 ms until painted, the same for a 9.5 MB file as for a tiny one. Monaco's model swap is about 17 ms of that; the rest is React changing the active tab and the browser painting.

**Invariants**

1. Monaco is an editor implementation, not the source of truth for Yavin documents.
2. Every open document has at most one canonical Monaco TextModel.
3. Editor operations never bypass DocumentService or Module 03 for persistence.
4. React renders the editor shell; Monaco owns the high-frequency editing state.
5. A change the document makes is applied to the model only when the model does not already hold that version, so edits and displays cannot loop.
6. Cursor, selection, scroll and undo history are editor state; the Document Model never holds them.

## Search

```text
SearchPanel (UI: query, options, results, replace)      src/components/layout/SearchPanel.tsx
   └─ searchWorkspace / replaceHits / describeSearchResult  src/services/search.ts
        └─ search_project / cancel_search (IPC)         src-tauri/src/workbench.rs
             └─ the bundled ripgrep (resources/search/rg.exe), via ide-workspace::process
```

**Ownership.**

| Owner              | Owns                                                                 |
| ------------------ | -------------------------------------------------------------------- |
| UI (`SearchPanel`) | the query, its options, the results shown, replacement               |
| `search.ts`        | one search's lifecycle: overlay, limits, cancellation                |
| `workbench.rs`     | validating the request and running ripgrep                           |
| DocumentService    | open documents' text; Search reads `buffers()` and never copies them |
| Resource rules     | identity                                                             |
| WorkspaceManager   | a search's lifetime: it is aborted with its workspace's signal       |

**Native.** `search_scope` refuses:

- a search for a workspace that is not the open one ("Workspace changed");
- a scope outside the workspace or that is not a folder;
- input over 16 KiB (query) or 10 MiB (buffer).

Searches are registered by id, at most 16 at once, so `cancel_search` can reach them. ripgrep's arguments come from `search_args`, where the query and each glob are single arguments. `.git` is always excluded, after the user's globs, so no glob can bring it back. ripgrep's own rules apply: `.gitignore` inside a repository, binary files skipped, files over 10 MiB skipped.

**Unsaved edits** (IDE-02). Documents that differ from their file are searched as the editor holds them. Their text goes to ripgrep on stdin, and their disk results are dropped.

- A saved open document's file says the same, so its disk results stand and it is not searched again. "Open files only" still searches every open document.
- Which documents are in scope (folder, globs, ignore rules) comes from one listing of the scope, run alongside the main search. The buffer searches run four at a time.
- Files are matched by resource identity, so a document keyed by another spelling of its path is still the same file.
- Measured on this machine, each ripgrep process costs about 0.3 s, mostly start-up. Before IDE-02, every open document cost one more process in sequence.

**Status.** `describeSearchResult` says exactly why results are missing:

- the first 10,000 shown (the match cap);
- ripgrep's 16 MiB output limit reached;
- some files could not be searched (locked or unreadable).

A cancelled search says "Search cancelled", a failed one "Search failed: …".

**Navigation.** A result opens its file and selects the exact match. The pending jump waits for the tab its document is actually keyed by (`documents.get` resolves any spelling). It reports a result whose line has changed since, and leaves nothing waiting if the file cannot be opened.

**Replacement.** A result's line must still read as it did, its line ending aside, or the replacement is refused as stale.

- ripgrep reports a CRLF file's lines with `\r\n`, the editor holds them with `\n`, and a closed CRLF file is rewritten in its own `\r\n`.
- An open document is changed by one undoable edit; a closed file by a guarded write.
- Replacement text is literal (no `$1`).

**Tests.**

- `workbench.rs` (`search_tests`) checks the arguments, scope refusal, job limits and cancellation, and runs searches through the real ripgrep: literal, regex, case, word, globs, hidden, ignored, `.git`, binary, stdin and listing.
- `search.test.ts` runs `searchWorkspace` against `search.fake.ts`, an in-memory stand-in that answers in ripgrep's own formats: scopes, the overlay and its identity, limits, cancellation and replacement.
- `tests/ui/search.spec.ts` covers navigation (across spellings, closed CRLF files, stale results), Replace and Undo, Replace All in an open CRLF document, cancellation, "Open files only", the status line, and a workspace switch.

**Not done.**

- ripgrep for macOS or Linux;
- fuzzy Quick Open;
- search history;
- `$1` replacement;
- an index.

## Settings

IDE-03 is the general settings foundation: user and workspace preferences, kept, validated, resolved and announced by one registry. What a setting _does_ stays with the subsystem it belongs to.

```text
SettingDefinition<T>   defined by its subsystem: id, title, description, default, scopes, parse (validation), control
      │                (editor/editorSettings.ts: EDITOR_SETTINGS)
SettingsRegistry       services/settings/settings.ts, one per window (`settings` in workspaces.ts)
      ├─ user values        yavin.settings.user                        {version: 1, values: {id: value}}
      └─ workspace values   yavin.settings.workspace:<WorkspaceId>     same shape
      resolve(definition, workspace) = workspace value ?? user value ?? default
      subscribe(workspace, listener) -> SettingChange {id, workspace, previous, value, source}
      ▼
owning subsystem applies it: the editor (useEditorSettings -> CodeEditor.updateOptions, in place)
SettingsView           components/settings/SettingsView.tsx: a view of the registry (and the terminal's store)
```

**Ownership.**

| Owner          | Owns                                                                                                                                                                                                                      |
| -------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The registry   | the framework: storage, validation by the definitions, resolution, change events, reset. It knows no setting and no component.                                                                                            |
| Each subsystem | its own definitions and their effect. The editor defines `EDITOR_SETTINGS` and applies them (`resolveEditorSettings`, `useEditorSettings`).                                                                               |
| The terminal   | its own settings, still (`terminalSettings.ts`, TERMINAL-07). The Settings view shows its shell-integration setting and default profile and changes them through that store and the profile registry, never copying them. |

Git's repository lists, the session file and Workspace Trust remain their owners' too.

**Scopes.** Each definition says where it may be set:

- `user`: everywhere;
- `workspace`: one workspace, by `WorkspaceId`, never its name. A workspace value overrides the user's.

Zoom is the window's, so it is user-only. With no folder open there is no workspace scope.

**Resolution and reset.** A setting resolves to the workspace value, else the user value, else the default. Resetting a scope removes its value, so the next one applies again: with default 14, user 18 and workspace 20, resetting the workspace gives 18, and then resetting the user gives 14.

**Validation.** Every value is validated at runtime by its definition, never by its TypeScript type alone: boolean, bounded or integer number, enum, or a one-line string of bounded length.

- A runtime value that is invalid throws `SettingsError` and changes nothing.
- An invalid stored value is ignored, reported once, and **kept** in the record, never silently deleted. The next scope or the default applies, and its valid siblings stand.
- A stored value for a setting this version does not know is kept as well.

**Persistence** follows T07's rules, implemented once in the registry:

- an unreadable record (not JSON, truncated, no version) is copied to `<key>.corrupt` before anything is written over it, and the defaults apply;
- a record from a newer version is not read and never written over;
- storage that is blocked or full still lets settings apply for the window.

Problems are reported once through the window's error banner (`takeProblems`, `onProblems`). Writes are immediate: settings change rarely. Version 1 is the first; a later version migrates on read, and an older Yavin leaves it alone.

**Change events.** There is no bus. A listener subscribes for one workspace, or for the user level, and hears only changes that move what _that_ workspace resolves to, with the previous and new values and their source.

- A user change reaches every workspace without an override. A workspace's change reaches only that workspace.
- Unsubscribing with nothing left drops the workspace's listener set.
- `useEditorSettings` subscribes for the workspace in the window, re-renders only for the editor's own settings, and hands `CodeEditor` a stable object, which applies it with `updateOptions`. Nothing is reloaded, no editor is recreated, and the terminal, Git and LSP are untouched.

**Editor settings.**

| Setting               | Values                                                     | Default                                       |
| --------------------- | ---------------------------------------------------------- | --------------------------------------------- |
| `editor.fontFamily`   | one line, at most 300 characters                           |                                               |
| `editor.fontSize`     | 6–48, integer                                              | 13. Lines are 22/13 times as tall, as before. |
| `editor.tabSize`      | 1–16                                                       |                                               |
| `editor.insertSpaces` | boolean                                                    |                                               |
| `editor.lineNumbers`  | on, relative, off                                          |                                               |
| `editor.wordWrap`     | boolean                                                    |                                               |
| `editor.theme`        | `yavin-dark`, `yavin-light` (the two themes Yavin defines) |                                               |
| `editor.zoom`         | 0.7–2, user only                                           |                                               |

- With nothing set, the editor is exactly as before.
- View › Word Wrap and Zoom In/Out/Reset write these settings, to the workspace if it holds a value, else to the user's. They were window state lost on restart, and there is still one store for each.
- Monaco's theme is the window's, so a diff follows it (`createDiffView` no longer forces the dark theme).

**Settings view.** The gear and Ctrl+, (File › Settings) open it in the editor's place, and opening a file closes it.

- It has User and Workspace tabs. The Workspace tab needs an open folder and overrides the User tab.
- A search box filters settings by title, description and id.
- Sections are Editor, then Tasks and Debug (JSON lists, applied with Apply), then Terminal.
- Each row shows its description, its value, where the value comes from (default, user settings, this workspace), and a Reset for the shown scope.
- An invalid entry is refused with its reason.

The Accounts button keeps its old action (the command palette); there are no accounts.

**Not settings.** Open tabs and the active tab (session), terminal sessions and their output, Git state, diagnostics, LSP runtime state and Explorer expansion are session or runtime state with their own owners. Nothing in Settings is written into a project: there is no `.yavin/`.

**Existing islands.**

| Island                                                                    | Decision                                                                              |
| ------------------------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| Terminal settings, profiles and layout                                    | keep: owned by `terminalSettings`                                                     |
| Session file, Workspace Trust                                             | keep: native, and not preferences                                                     |
| Git repository lists                                                      | keep: Git's                                                                           |
| Local Git `maxBlobBytes`                                                  | keep: the store's own format                                                          |
| Commit drafts                                                             | keep: data, not preferences                                                           |
| Minimap look; panel view; SCM sort, tree, grouped, sections; Outline open | migrate later: view preferences with their own menus and tests, low value to move now |

**Deferred:** File › Preferences submenus, project `.yavin/` settings, and syncing.

**Tests.**

- `services/settings/settings.test.ts` covers:
  - resolution, override and reset;
  - workspace isolation;
  - runtime validation;
  - persistence across a restart;
  - an invalid stored value kept, with its siblings surviving;
  - malformed and truncated records, the `.corrupt` copy, a newer version, failing storage;
  - events (previous, value, source), isolation and unsubscribing.
- `services/settings/editorSettings.test.ts` covers the defaults matching the old editor, each setting reaching Monaco's options, validation, workspace isolation and a restart.
- `tests/ui/settings.spec.ts` covers:
  - the gear and Ctrl+,;
  - live application, restart and reset;
  - invalid input;
  - the theme;
  - Word Wrap and Zoom remembered;
  - a workspace override across a switch and back, and its reset to the user value;
  - a corrupt record reported once;
  - the terminal's settings through its own store.

## Run and tasks

IDE-04 is the task runner: named commands that run in the workspace's terminals, in dependency order, with Workspace Trust enforced and their errors reported in Problems. It adds no way of starting a process: a task is a terminal session whose shell runs one line and ends.

```text
Run command / Run view (App.tsx, components/layout/RunPanel.tsx)
      ▼
TaskService            services/tasks/service.ts, one per workspace (WorkspaceServices.tasks)
      ├─ tasks          configuredTasks(settings)                  IDE-03: tasks.definitions, user + workspace
      ├─ plan           planTask(tasks, id)                        dependencies first, cycles refused (plan.ts)
      ├─ trust          readTrust() before every execution        Workspace Trust, the native decision
      ├─ prepare        profiles.resolve + taskShellArgs + cwd     every task of the plan, before any starts
      ▼
TerminalService.open / restart (TERMINAL-03): a dedicated session per task, its profile the task's shell line
      ▼
native terminal (portable-pty, ConPTY, Job Object) -> output -> Terminal UI
                                                          └─> TaskOutputMatcher -> existing MATCHERS
                                                                  ▼
                                      publishProblems("task:<id>") -> Problems store -> Monaco markers
```

**Definition and execution.** A `TaskDefinition` (`tasks/model.ts`) is configuration: `id`, `label`, one-line `command`, `args`, `cwd`, `env`, `profile`, `dependsOn`, `group` (build or test), `isDefault`, `problemMatcher` and `presentation` (`reveal` always/silent/never, `clear`). A `TaskRun` is one execution of one task: its `executionId`, `state`, the execution it runs before (`parent`), its terminal session, exit code, times and error. Runs are kept in memory only, the active ones and the last 20 finished.

**Ownership.**

| Owner            | Owns                                                                                                                                                                   |
| ---------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| TaskService      | which tasks there are (read from settings), dependency planning, the trust check, run lifecycle, cancellation requests, and which diagnostics a run's output produced. |
| SettingsRegistry | the task definitions and their persistence (`tasks.definitions`, user and workspace scope).                                                                            |
| TerminalService  | the sessions, the native processes (through the Rust terminal), and output.                                                                                            |
| TerminalUi       | which terminal is shown, and clearing a reused one.                                                                                                                    |
| Problems store   | the diagnostics, by owner; the editor's markers follow it.                                                                                                             |
| Workspace Trust  | the trust decision (`readTrust`, native).                                                                                                                              |

**TaskService does not own:** PTYs, native processes or their ids, terminal output buffers, diagnostics after publishing them, editor markers, workspace identity, settings persistence or trust. It never calls a native command itself and never kills a process: Stop writes Ctrl+C to the task's terminal and, if the task is still running after 3 s, asks `TerminalService.kill` (the Job Object) to end it.

**Configuration.** `tasks.definitions` is a structured setting (a JSON list), edited in Settings › Tasks (Run › Configure Tasks opens it there).

- Every entry is validated by `readTask`: ids `[A-Za-z0-9._-]{1,64}` and unique, a one-line label (≤ 100) and command (≤ 4000), known dependency ids with no self-dependency or duplicates, known problem matchers (`tsc`, `eslint`, `cargo`, `ruff`), `isDefault` only with a group. An invalid list is refused with the reason and nothing changes; an invalid stored list is kept and ignored, like any setting.
- User and workspace lists are merged by id, the workspace's task replacing the user's of the same id. Nothing is written into the project.

**Shell lines.** A task runs in its profile's shell (the workspace's default when none is named), started to run the line and end (`tasks/shell.ts`):

| Shell                    | Started as                | Extra arguments            |
| ------------------------ | ------------------------- | -------------------------- |
| bash, zsh, sh            | `-c <line>`               | `'…'`, `'` written `'\''`  |
| fish                     | `-c <line>`               | `'…'`, `\` and `'` escaped |
| pwsh, Windows PowerShell | `-NoLogo -Command <line>` | `'…'`, `'` written `''`    |
| cmd                      | `/d /s /c <line>`         | plain tokens only          |

The line reaches the shell as one argument (portable-pty quotes it by the Windows argv rules). cmd reads its command line raw, so a `"` in the line, or an argument that is not a plain token, is refused (`UnsupportedShell`) rather than guessed at. `terminal_tests.rs` (`a_task_line_reaches_bash_cmd_and_powershell_intact_with_its_exit_code`) proves these shapes against real shells, exit codes included. Shell startup files are not changed.

**Dependencies.** `dependsOn` tasks run first, sequentially, in the order listed, each once per execution, the task itself last. A cycle (`a → b → a`), an unknown task or a bad dependency is reported before anything starts. When a dependency fails or is stopped, the tasks after it are marked failed (`Not run: "X" before it did not succeed.`) or cancelled and never start. Parallel dependencies are not supported.

**Lifecycle.** `pending → starting → running → succeeded | failed | cancelled`, and no other move (`canMove`). A run's result is its shell's exit code: 0 succeeds, anything else fails. A stopped run is cancelled whatever its code. A terminal that fails, is closed or restarted under it fails the run. One execution of a task at a time (`AlreadyRunning`).

**Terminals.** Each task has a dedicated terminal, "Task: <label>". A later run reuses it (restarted, and cleared unless `clear` is false) when its shell and folder are unchanged and it has ended; otherwise the old one is closed and a new one opened. `reveal: "always"` shows it as it starts; `silent` shows it only on failure; `never` never does.

**Problems.** A task's output is read line by line (ANSI and OSC sequences removed, lines capped at 8 KiB) by its `problemMatcher`s, the same `MATCHERS` the checkers use. When it ends, its diagnostics are published under the owner `task:<id>`, replacing that task's last ones; paths resolve against the task's folder to canonical resources and only files inside the workspace's folders are kept (`resolveTaskDiagnostics`). A stopped run publishes nothing. Checker diagnostics are separate owners and are untouched.

**Trust and no workspace.** Every execution asks Workspace Trust first; an untrusted folder runs nothing and the window opens the trust dialog (`TrustDenied`). There is no task store of its own and no second trust store. With no folder open, the Run view says so and the Run commands are disabled (`NoWorkspace`).

**Workspace isolation.** Each workspace has its own TaskService, reading that workspace's settings and launching in that workspace's terminals. Closing or switching the workspace disposes it: what its tasks are running is killed and marked cancelled.

**Errors** (`TaskError.code`): `NoWorkspace`, `UnknownTask`, `NoDefaultTask`, `AmbiguousDefault`, `InvalidConfiguration`, `InvalidDependency`, `DependencyCycle`, `DependencyFailed`, `AlreadyRunning`, `TrustDenied`, `ShellUnavailable`, `UnsupportedShell`, `InvalidCwd`, `TerminalFailed`, `Cancelled`. Each is shown with its message in the window's error banner.

**UI and commands.** The Activity Bar's Run icon opens the Run view: Run Build Task, Run Test Task, the tasks with Run, and executions with their state, exit code, Show terminal and Stop. The Run menu holds:

| Command            | Id                | Does                                                                         |
| ------------------ | ----------------- | ---------------------------------------------------------------------------- |
| Run Task…          | `run.task`        | a list of the tasks to choose from                                           |
| Run Build Task     | `run.build`       | Ctrl+Shift+B: the default build task; a choice when several could be default |
| Run Test Task      | `run.test`        | the same for test                                                            |
| Show Running Tasks | `run.showRunning` | opens the Run view                                                           |
| Stop Task          | `run.stop`        | stops the running task, or offers a choice; disabled when nothing runs       |
| Configure Tasks    | `run.configure`   | opens Settings filtered to Tasks                                             |

**Not in IDE-04.** Debugging, launch configurations, background or watch tasks (a task that never ends is shown running until stopped), parallel dependencies, variable substitution (`${file}`…), task auto-detection from `package.json` or `Cargo.toml`, and a `tasks.json` in the project.

## Debug / DAP

IDE-05 is the debugger foundation: real debugging over the Debug Adapter Protocol. Yavin speaks DAP to a debug adapter, and the adapter debugs the program. There is no language-specific debugging logic in Yavin and no scraping of terminal output.

```text
Run › Start Debugging / Debug view / gutter / Debug Console     (App.tsx, DebugPanel, CodeEditor, DebugConsoleView)
      ▼
DebugService           services/debug/service.ts, one per workspace (WorkspaceServices.debug)
      ├─ configurations   debug.configurations, debug.python       IDE-03 settings (config.ts)
      ├─ breakpoints      the workspace's set, by ResourceId        breakpoints.ts (window-level registry)
      ├─ trust            readTrust() before anything starts        Workspace Trust
      ├─ preLaunchTask    TaskService.run (IDE-04)                  optional, per configuration
      ▼
DapConnection          services/debug/connection.ts: seq, request_seq correlation, events, reverse requests, cancel, timeouts
      ▼
AdapterTransport       services/debug/nativeTransport.ts: dap_start / dap_send / dap_stop, dap-message / dap-exit events by session number
      ▼
native dap.rs          allow-listed adapters, trust-gated, on ide_workspace::lsp_process::ServerProcess
      ▼                (Content-Length framing in lsp_framing.rs; Job Object; kill_tree; exit report)
debug adapter (debugpy) ─► debuggee
```

**Ownership.**

| Owner                             | Owns                                                                                                                                                                                                   |
| --------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| DebugService                      | debugger orchestration: the session and its lifecycle, threads, the selected stack, scopes, variables fetched one level at a time, the Debug Console, breakpoint sync, and where the editor should be. |
| DapConnection                     | the protocol over whole messages: numbering, matching, events, the adapter's own requests, cancellation, malformed messages.                                                                           |
| native `dap.rs` + `ServerProcess` | the adapter's process: start (allow-list, trust), stdin/stdout framing, its end, and ending it and everything it started.                                                                              |
| The debug adapter                 | debugging itself: launching or attaching to the program, breakpoints, stepping, evaluation.                                                                                                            |
| Breakpoints (`breakpoints.ts`)    | the workspace's breakpoints by canonical resource, enabled or not, and the adapter's verdict as the session reports it.                                                                                |
| `editor/debugMonaco.ts`           | the gutter: breakpoint glyphs and the paused line as Monaco decorations, by the model's document's ResourceId.                                                                                         |

**DebugService does not own:** processes or their handles (the native host does, and the renderer never sees one), terminals (TerminalService), tasks (TaskService: it asks it to run a preLaunchTask), diagnostics (Problems: no stack frame, variable or breakpoint is ever published there), language intelligence (LSP), editor models or decorations, workspace identity or lifecycle (WorkspaceManager), settings persistence (SettingsRegistry) or trust. There is no global event bus: views subscribe to the service and to the breakpoint set.

**No second process system.** A debug adapter runs on the same process host as the language servers (`ServerProcess`): DAP's base protocol is LSP's (`Content-Length` header, JSON body), so the framing is shared and already handles a message split across reads, several messages in one read, a malformed header (the session ends: the stream cannot be resynchronized) and an end in the middle of a message. The adapter and everything it starts, the debuggee included, is in the servers' Job Object, so nothing outlives Yavin. An `ide-dap` crate predated this module; it was an unused placeholder and was removed in #145, because the transport did not need a crate of its own.

**Adapters (allow-list).** `dap.rs` knows each adapter by id with a fixed command line, as `lsp.rs` knows its servers: the renderer never names a program. The one adapter today is **debugpy** (`python -m debugpy.adapter`), the standard stdio DAP adapter for Python, a language Yavin already supports (pyright, pylsp, ruff). It was chosen after an audit of this machine and the repository: no other stdio adapter (gdb, lldb-dap, codelldb, dlv, netcoredbg, a standalone js-debug) was present, and debugpy was (bundled with the VS Code Python debugger extension, and installable with `pip install debugpy`). The one thing the user may choose is which Python runs it (`debug.python`), and only an existing interpreter named `python…` or `py` is accepted. `adapters.ts` turns the adapter-neutral configuration into the adapter's `launch` / `attach` arguments; nothing else is adapter-specific.

**Configurations** are the structured setting `debug.configurations` (user and workspace, a workspace entry replacing the user's of the same id; Settings › Debug, Run › Configure Debugging): `id`, `name`, `adapter`, `request` (`launch` / `attach`), `program`, `cwd` (relative to the workspace root or absolute inside it), `env`, `args`, `stopOnEntry`, `port` (attach to a debuggee on this machine) and `preLaunchTask`. Every field is validated, with the reason for an invalid entry. There is no `launch.json` and no `.yavin/` file.

**Lifecycle.** `created → starting → initializing → running ⇄ stopped → terminating → terminated`, with `failed` from any live state; no other move (`canMove`). Starting is the protocol's own sequence: `initialize` (capabilities), `launch` / `attach` sent, the `initialized` event awaited (before or after the launch is answered: debugpy answers `launch` only after configuration), then `setBreakpoints` per file, `setExceptionBreakpoints` (no filter chosen), `configurationDone`, and the `launch` answer. Each session has a generation: an event, answer or close of a session that is no longer the current one changes nothing.

**Stopped state.** On `stopped` the service records the reason, asks for `threads`, selects the stopped thread, asks for its `stackTrace`, selects the first frame with a file (not one the adapter de-emphasized), shows it in the editor through the window's `openLocation` (by path, resolved to the document by resource identity), asks for that frame's `scopes`, and fetches the first inexpensive scope's variables, one level. Children are fetched only when expanded, once per stop, and a request already on its way is shared. Each stop and resume bumps an epoch: a stack, scope or variable answer for a stop that is over is dropped, so a slow answer can never show a frame as current after the program continued. On `continued`, or once `continue` / a step is answered, the frames, scopes, variables and the paused line are cleared.

**Commands.** Continue, Step Over (`next`), Step Into (`stepIn`), Step Out (`stepOut`) and Pause are DAP base requests every adapter has; they are enabled by state (paused, or running for Pause). Restart is offered only when the adapter has `supportsRestartRequest`. Stop sends `terminate` when the adapter supports it and the session launched its program, then `disconnect` (`terminateDebuggee` for a launch), then ends the adapter's process, whatever it answered. Run menu: Start Debugging (F5; Continue when paused), Stop Debugging (Shift+F5), Restart Debugging (Ctrl+Shift+F5), Continue, Pause (F6), Step Over (F10), Step Into (F11), Step Out (Shift+F11), Toggle Breakpoint (F9), Remove All Breakpoints, Configure Debugging.

**Breakpoints.** Identified by `ResourceId` (never a path string) and line, with an optional column, enabled or not, and `verified` as the adapter last said (`null` with no session). The set is per workspace and lives as long as the window: switching file or workspace and back keeps it. A click in the editor's glyph margin (or F9) toggles one; the Debug view lists them with enable, remove and Remove All. During a session each change sends `setBreakpoints` for that file only, its enabled breakpoints in order; a newer request for the file makes an older answer void. The adapter's verdict, and its later `breakpoint` events, mark each one verified or not. The gutter shows a set breakpoint as a red dot, one the adapter refused as a hollow ring (its reason on hover), and a disabled one dimmed. Breakpoints are not kept across restarts of Yavin yet.

**Debug Console.** The session's output (DAP `output` events: stdout, stderr, the adapter's console; telemetry is ignored), joined into lines as the stream arrives, and expressions evaluated with `evaluate` (`context: "repl"`) in the selected frame, only while paused. It is not a terminal: nothing reaches a shell.

**Trust boundary.** Debugging runs the project's code, so it is gated twice: the service asks Workspace Trust before anything starts (no task, no adapter, no program), and the window opens the trust dialog when it is refused; `dap_start` refuses an untrusted folder natively as well. There is no trust store of its own.

**Workspace lifecycle.** Each workspace has its own DebugService; disposing the workspace (closing it or switching away) ends its session: `disconnect`, then the adapter's process, which takes the debuggee with it. `enter_workspace` also ends every native adapter, and a reloaded page ends its predecessor's (`dap_stop_all`). Yavin exiting ends them all.

**Terminal and task boundary.** The debugger does not use terminals: the program's output arrives through the adapter (`console: "internalConsole"`), and the adapter's `runInTerminal` request is answered as unsupported. A configuration's `preLaunchTask` is run by TaskService, in its terminal, to its end; only a task that succeeded lets the session start. The two services stay separate: DebugService only asks TaskService to run a task.

**Problems / LSP boundary.** Debugger state is execution state and stays in the Debug view and the gutter: nothing is published to Problems, and language servers are not involved.

**Errors** (`DebugError.code`): `NoWorkspace`, `AdapterUnavailable`, `AdapterFailedToStart`, `MalformedMessage`, `InitializeFailed`, `LaunchFailed`, `AttachFailed`, `UnsupportedCapability`, `InvalidConfiguration`, `TrustDenied`, `SessionTerminated`, `EvaluateFailed`, `StaleSession`, `AlreadyRunning`, `NotStopped`, `PreLaunchTaskFailed`, `RequestFailed`, `Cancelled`, `Timeout`. Native errors arrive as `Code: message` and keep their code. Each is shown as a sentence; raw protocol is never put in front of the user.

**Not in IDE-05.** Remote debugging (attach is to this machine only), conditional breakpoints, logpoints, function and data breakpoints, an exception-breakpoint UI, watch expressions, setting variables, multiple simultaneous sessions, `runInTerminal`, breakpoints kept across restarts, and adapters other than debugpy.

## Language servers (LSP platform)

Language intelligence comes from language servers, through a platform under the Monaco editor. None of it owns a document: the Document Model does.

```text
                  Monaco (editing surface)
                     ^            | provider calls
    markers          |            v
Problems store <- src/editor/lspMonaco.ts (LSP <-> Monaco, conversions only)
       ^                          | request(document, method)       edits
       |                          v                                   v
       +-- diagnostics -- src/services/lsp/manager.ts --------> workspaceEdit.ts -> DocumentService
                               |  ^ documents' events                          -> Module 03 file ops
                  one client per server & folder (client.ts: lifecycle, initialize)
                               |
                         jsonrpc.ts (requests, notifications, cancellation, timeouts)
                               |
            nativeTransport.ts -> lsp_start / lsp_send / lsp_stop  (src-tauri/src/lsp.rs)
                               |
            ide-workspace: lsp_process.rs (process, pipes)  lsp_framing.rs (Content-Length)
                               |
                         the server process, in the workspace folder
```

| Owner              | Owns                                                                               |
| ------------------ | ---------------------------------------------------------------------------------- |
| Document Model     | document content, versions, dirty state -- what a server is told, and nothing else |
| Monaco             | the editing surface; widgets (suggest, hover, peek, rename box)                    |
| Language servers   | language intelligence: answers about a document at a version                       |
| Problems store     | diagnostics, per owner (`lsp:<server>                                              | <folder>:<uri>`), feeding markers and the view |
| Filesystem (03/04) | disk; nothing in this platform writes to it                                        |

**Native side.** `src-tauri/src/lsp.rs` is an allow-list, like the checkers: each server id has a fixed program and fixed arguments (`typescript-language-server --stdio`, `rust-analyzer`...). The renderer picks an id and a folder; nothing it sends becomes part of a command. Starting one requires the folder to be trusted (Restricted Mode starts none). The program is looked for in the project's `node_modules/.bin` (for npm-installed servers) and on `PATH` (absolute folders only; on Windows `.exe`, then `.cmd`/`.bat`, never a suffix-less name). The working directory is validated to be inside the workspace, and the environment is Yavin's own.

**A project's own server (EXT-33 E0.1).** Trust is necessary but not sufficient when the program found lies inside the workspace: the project's `node_modules/.bin`, or a `PATH` folder within it. The server then runs only once the user has chosen it for that workspace.

- Until then, starting fails with `needs-approval:`. The status item shows "TypeScript: choose server" (state `approval`: a warning, no restart loop).
- Clicking it offers the project's server or the installed one. `lsp_choose_program` takes only the server id, folder and choice, re-resolves and hashes natively, and records the choice in `project-servers.json` (app config directory).
- "Project" runs only while the chosen artifact's path and SHA-256 match. A changed file asks again.
- "Installed" looks on `PATH` only; if that still resolves inside the workspace, or the installed server would auto-load a workspace file, it is refused rather than run project code unchosen.

The approval binds to the _code that actually runs_ (EXT-33 E0.3): the server program when it is inside the workspace -- judged by its selected location, so a `node_modules/.bin` symlink leading outside still counts (V6) -- or a file the server loads from the workspace even when its own program is installed, such as TypeScript's `node_modules/typescript/lib/tsserver.js` (V3). The hash covers that artifact (for TypeScript, the `tsserver.js`), not merely the entry shim, so choosing it is a decision to run the project's code.

**Checkers** (`checkers.rs`: `npx --no-install tsc`, `npx eslint`, `cargo check`) run the project's own tooling, and ESLint loads the project's JavaScript config. This runs only when the folder is trusted (the command requires trust), the same policy as tasks and the terminal; it is not the per-server approval above. The launcher is resolved on absolute `PATH` only.

**Shims.** A `.cmd`/`.bat` runs as `cmd.exe /e:ON /v:OFF /d /c ""<shim>" <args>"`, with Rust's batch escaping (since 1.77.2). Arguments are fixed by the allow-list. See `PROCESS_CAPABILITY_DESIGN.md` §18.3 for the observed escaping and the residual risk. `lsp_process.rs` spawns it without a console window, turns its stdout into whole messages (`lsp_framing.rs`: `Content-Length` framing, bodies reassembled across reads and multi-byte characters, a malformed header ends the session because the stream cannot be resynchronized), forwards stderr lines to the Language Servers output channel, and reports its exit. Stopping kills the process tree (`taskkill /T` on Windows), and every server is stopped when the window exits. On Windows every server is also put, as it starts, in one Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, whose handle Yavin holds until it ends: however Yavin ends -- closed, killed from Task Manager, crashed -- Windows ends the servers and everything they started (a TypeScript server's `tsserver`, say), with no orderly exit needed.

**Lifecycle.** A client (`client.ts`) is `starting -> initializing -> ready`, then `stopping -> stopped`; a process that goes away is `crashed`; one that never comes up (spawn refused, `initialize` failed or timed out) is `failed`; a server that is not installed is `unavailable`; Restricted Mode is `disabled`. `initialize` sends the client's capabilities (only what is implemented), the root and workspace folders, the server's initialization options; the answer's capabilities, server info and position encoding are kept. Shutdown is `shutdown`, then `exit`, then the process is ended if it has not gone within a timeout. Server-to-client requests are answered: `workspace/configuration` (from the registry's settings), `workspace/workspaceFolders`, `workspace/applyEdit` (through the engine), capability registration, progress; logs go to the output channel.

**Which server.** `registry.ts` maps a language id to servers in order of preference, with their settings and timeouts; the first installed one is used. A server is identified by its id and the workspace folder (`ResourceId`) a document belongs to (`folderFor`): one server per language and folder, two folders get two. Documents outside every folder are not sent.

**Document synchronization.** The manager listens to the Document Model, never to Monaco:

- `opened` -> `didOpen` (text and version); `changed` / `reloaded` -> `didChange`; `saved` -> `didSave`; `closed` -> `didClose`; `sourceChanged` (Save As, a rename) -> `didClose` of the old URI and `didOpen` of the new one (possibly with another server).
- LSP versions are the document's own versions. A change is sent only for a newer version than the server has, so an older state can never follow a newer one.
- Incremental sync sends the one changed span (`changedSpan`, found with native string comparison), converted to a range in the server's position encoding; full sync sends the text; servers with neither are not told about changes.
- Positions (`positions.ts`) convert between UTF-16 offsets and LSP positions in UTF-16, UTF-8 or UTF-32, never splitting a surrogate pair, with line breaks of any kind. Document text is always `\n`; the file's own line endings are the Document Model's to restore on save.
- Untitled documents are sent only to servers that handle them (`untitled:` URIs); proposed documents never (they share their file's URI).

**URIs.** `uris.ts` is the one conversion: a `ResourceUri` goes out as RFC 8089 (`file:///C:/My%20Project/a.ts`); anything a server sends -- including VS Code's `file:///c%3A/...` -- is parsed back to a `ResourceUri` and compared by `ResourceId`, never as a string. Monaco's URIs stay `monacoHost.ts`'s; the adapter maps between models and documents through the bridge.

**Stale results and cancellation.** Every request is made at the document's current version; when the answer comes, a document that changed (or closed) meanwhile makes it a `StaleResultError`, and nothing is shown or applied from it. Monaco's cancellation tokens become `$/cancelRequest` (typing again, closing, a newer request); every request has a timeout; a closed connection rejects everything pending. The one exception is completion: typing on while the list is being fetched moves the document on, and Monaco filters the answer against what was typed since (cancelling the request itself when it no longer applies), so a completion answer for the same document is used even a few keystrokes late -- dropping it left the list closed while typing quickly.

**Diagnostics.** `publishDiagnostics` goes to the Problems store, per server and document (empty clears it). A publication for an older version than the server has is dropped. A document's diagnostics are cleared when it closes, is renamed or saved as another file, when its server crashes or is restarted, and when the workspace closes. The adapter draws the store as Monaco markers (squiggles, the hover, `F8`), also in read-only files; the Problems view lists them with their source.

**Problems and checkers (IDE-01).**

- **One file, one identity.** The store holds each diagnostic's file as its canonical path.
  - Language servers' come from their `file:` URIs.
  - A checker's are resolved before they are published (`problemLocations.ts`), against the folder the checker actually ran in, which `run_checker` reports as `root`. Resolution uses the resource rules (`resolveWithin`), never string concatenation.
  - Relative, absolute, `\?\`, either separator and `file:` URIs all reach the same path.
  - A path outside that folder is not one of the workspace's files: it is not published, and the view says how many were left out.
- **Compared by `ResourceId`.** Markers, grouping in the view, and the "Current file" filter all compare `ResourceId` (`problemResourceId`). A language server's and a checker's diagnostics for one file are one group.
- **Owners are never merged.** The same error from `tsc` and from the TypeScript server is listed twice, each with its source, as VS Code lists them.
- **Hints** are kept as `info` with `hint: true`, so the counts are unchanged. They are their own kind in the view: a "hints" toggle and a fainter mark. Monaco draws them as hints.
- **The checker service.** Running a checker is `CheckerService`'s (`panel/checkers.ts`), one per workspace (`WorkspaceServices.checkers`). The Problems view shows its state and asks it to run or stop.
  - A newer run replaces an older one, whose late answer changes nothing.
  - Disposing the workspace stops a run in progress and publishes nothing it returns.
- **Run outcomes.** `run_checker` answers `{outcome, output, code, root}`.
  - A stopped run (`cancelled`) or one past its 10-minute deadline (`timedOut`) is an outcome, said plainly ("TypeScript was stopped.", "TypeScript timed out and was stopped."), not a failure.
  - Only a checker that cannot start, or exits non-zero with nothing to show, is a failure.
  - The native side tells these apart through `process::capture_classified`; the string API the Git commands use is unchanged.
  - A finished run clears the cancel slot only if the slot is still its own, so a newer run always stays stoppable.
- **Launching.** A checker's program is found the way a language server's is (`lsp_process::resolve_program`). On Windows `npx` is the npm `npx.cmd` shim, which `Command::new("npx")` never found. Its arguments stay fixed, and it stays trust-gated and allow-listed.
- **Navigation.** Clicking a problem goes through the editor's own `openLocation`, which waits for the file to be in front and then selects the exact line and column. The editor clamps a stale location to the nearest real position (`model.validateRange`). A file that cannot be opened is reported once, and no pending jump is left behind.
- **Not done (deliberately).** There is no virtualisation of the list and no cap on diagnostics: markers are rebuilt from the whole store on each publish. That is unchanged and unmeasured, and belongs to a performance module if it is ever needed.

**Language features.** Providers are registered per server when it first becomes ready, for the Monaco languages of its languages, and only for what its capabilities advertise -- a feature a server lacks has no provider and no command (menu items are disabled with the reason). Implemented: completion (with resolve, snippets, text edits, additional edits, commit characters, deprecated tags), hover (Markdown shown as untrusted text), definition, declaration, type definition, implementation (navigation through the window: another file opens as any file does), references (Shift+F12: a list to pick from, because Monaco's peek view cannot show files that are not open), rename (prepare, then the edit through the engine), formatting (Format Document and Format Selection, each offered only where the server advertises it; the server's edits are validated as untrusted input — a malformed range or non-string text rejects the whole result rather than formatting from it — and Monaco's applied edits reach the Document Model through the editor-model bridge, keeping dirty state and undo), range and on-type formatting, code actions (quick fixes, refactorings, source actions, command-backed actions), document symbols (the Outline view, the symbol breadcrumbs, `@` in the palette), workspace symbols (`#` / Ctrl+T), signature help, document links, semantic tokens (full and delta; colours in the theme; a server that counts in UTF-8 or UTF-32 has its deltas applied to the previous result and the whole result re-encoded to UTF-16 for Monaco, `semanticTokens.ts`; a malformed full response — not a whole number of 5-value tokens, or a negative/fractional/over-large value — is rejected rather than coerced into a `Uint32Array`, and a delta that cannot be cleanly applied to the retained previous result makes the provider recover with a fresh full request instead of drawing a corrupt array; the editor falls back to its native tokenizer, never to garbage), inlay hints, CodeLens (with resolve). Server commands run only if the server advertised them (`executeCommand`); VS Code's `editor.action.showReferences` from a lens opens the references list.

**WorkspaceEdit.** `workspaceEdit.ts` is the one way an edit from a server (rename, code action, `workspace/applyEdit`) -- and later AI changes and refactorings -- is applied:

```text
WorkspaceEdit -> check everything -> DocumentService.edit (text, undoable, unsaved)
                                   -> create / rename / delete file (Module 03 operations)
```

Everything is checked before anything changes: every target resolves, every versioned document is still at its version (else stale), no target is read-only (unless the user chose Edit Anyway), no proposal is edited, no edits overlap. One failure refuses the whole edit, and documents opened only to check it are closed again. Files not open are opened for the edit and left open, unsaved, with tabs. A file operation failing part-way stops there and says what was done. Nothing is written: saving is the user's.

**Workspace folders and watched files.** Servers are told about the workspace's folders in `initialize`. When a folder is added or removed (the Explorer's roots reset), servers that advertise `workspace.workspaceFolders.changeNotifications` get `workspace/didChangeWorkspaceFolders` instead of a restart; the servers of a removed folder stop, with their diagnostics cleared, and documents of an added folder get their servers. Only a change of trust restarts everything. Servers register the files they want to hear about (`client/registerCapability` for `workspace/didChangeWatchedFiles`; the client advertises dynamic registration and relative patterns); every Module 02 watcher batch -- Yavin's own operations included -- is matched against their glob patterns (`glob.ts`: `**`, `*`, `?`, `{a,b}`, `[a-z]`, `[!a]`, case-insensitive on Windows) and watch kinds, and forwarded as `didChangeWatchedFiles` (a rename is the old file deleted and the new one created). A restarted server registers afresh.

**Outline and breadcrumbs.** `outline.ts` asks the server of the document in front for its symbols when it comes to the front, again 300 ms after the last edit, and when its server becomes ready; an answer for an older text or another document is dropped (the last good outline stays rather than flickering). A symbol tree is kept as the server sends it; a flat `SymbolInformation` list is nested by containment; positions become the editor's (UTF-16). The Outline is a section under the Explorer's tree (collapsed until opened, as VS Code's is, so the tree keeps its height; its open state remembered): the symbols in document order, foldable, the one the cursor is in marked, a click putting the cursor on its name. The breadcrumbs above the editor add, after the file's path, the chain of symbols containing the cursor, each clickable.

**Crash recovery.** A crash clears the server's diagnostics and restarts it after a backoff (0.5 s, 2 s, 5 s); a ready server is told every open document again from the Document Model. More than three crashes within three minutes leaves it `failed`, with the reason; clicking the status or View › Restart Language Servers starts it again with the count reset.

**Status.** The status bar shows the server of the file in front: its name when ready, "starting…" / "restarting…" while it is, "not installed", "Restricted Mode", "crashed" or "not running" (with the reason) otherwise. The Language Servers output channel has the servers' own log.

**Tests.** A deterministic fake server (`fakeServer.ts`, no imports) implements everything above and keeps its own copy of each document from the changes it is sent, so a synchronization bug is a wrong answer. The unit tests run it in memory (`testing.ts`); the UI tests bundle it into the page in place of the native commands (`tests/ui/lsp-harness.ts`), so the manager, client, JSON-RPC and Monaco adapter under test are the real ones. The native framing and process layer is tested with a real Node process, including the Job Object ending a server and its own child when the job's handle closes. A real server is tested too, where the project's dependencies are installed (`typescript-language-server`, pinned as a dev dependency): natively, found in `node_modules/.bin` (the npm `.cmd` shim on Windows), initialized over framed stdio and shut down with exit code 0; and in TypeScript (`realServer.test.ts`), the real client and manager driving it through initialize, document sync (an incremental edit), diagnostics, hover, definition, completion and a cross-file rename.

**Performance** (development machine, fake server): a keystroke in a 1.1 MB file costs the sync about 1.7 ms (the changed span and its position; incremental changes of ~170 bytes); twenty keystrokes send 3.5 KB. A server starts and initializes in under 0.6 s (fake; a real server is its own). Completion and diagnostics appear in 0.1-0.25 s. Requests are asynchronous; React never waits on a server.

**Invariants**

1. LSP never owns document contents.
2. LSP never writes files directly.
3. WorkspaceEdits always pass through the WorkspaceEdit engine and DocumentService.
4. Filesystem writes always pass through Module 03/04.
5. Monaco never communicates directly with the filesystem.
6. Stale LSP results cannot overwrite newer document state.
7. Language servers cannot bypass Yavin's trust and security controls: fixed command lines, trusted folders only, advertised commands only.

## Workspace lifecycle

A workspace is the folder (or folders) a window has open, and it is an isolation boundary: nothing that belongs to one workspace -- state, services, watchers, processes, caches, asynchronous work -- may affect another. The bug that motivated this was Source Control still showing folder A's repository after folder B was opened, because the Git registry was one object for the whole application, remembered one list for every folder, and deliberately left the active repository alone when a folder was opened.

```text
Application
     │
WorkspaceManager (services/workspaceManager.ts; the window's instance: services/workspaces.ts)
     │ open(folders)                                   one live context at a time
┌────┴──────────────┐
│                   │
W-A (generation 7)  W-B (generation 8)
closing → closed    opening → active
 │                   │
 dispose, in order:  services made:
  Git registry        Git registry (restores, opens each folder's repository)
  checker cancelled
  terminals detached  the window then resets its own UI state for B
  Problems cleared    (documents, editor views, tabs, Explorer; terminal panel remounted)
  owned cleanups
```

**Identity.** `WorkspaceId` is the folders' `ResourceId`s, sorted -- never a path string: every spelling of a folder is one workspace, and a multi-root workspace is one identity. The window with no folder is the empty workspace.

**Lifecycle.** A context is `opening` while its services are made, `active` once they are, `closing` while they are disposed and `closed` after. Every activation has a **generation**, increasing for the life of the window: A, then B, then A again are three generations, and the second A is a new context with the same identity. There is no way back from `closing`; suspending a workspace to resume it later is a later module.

**Switching.** `open(folders)` with the same folders keeps the workspace. Other folders close the current context completely before the next exists: its services first, then everything it owns (`own`), newest first; one failure is logged and never stops the rest. Opening quickly A → B → C closes A once, never makes B, and answers every caller with C. Every way into a folder (startup, the default workspace, Open Folder, the recent list) goes through `loadWorkspace`, which opens the workspace before the Explorer lists anything. The native side replaces its workspace only once the new folder has opened; a folder that cannot be opened leaves the old workspace exactly as it was.

**Failure.** If a workspace's services cannot be made, the window is left in the empty workspace (and if even that fails, in the closed old one, which is inactive) -- never with one workspace's UI over another's services.

**Stale work.** A context's `signal` is aborted and `isActive()` becomes false when it starts closing. Work that awaits captures the context (or its request's own identity) and checks before applying:

| Boundary                    | Protection                                                                                                                                                                                                       |
| --------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Git open, refresh, events   | the disposed registry is inert (no repositories, no persistence, no notifications); a late open is closed                                                                                                        |
| Git watcher events          | routed to the workspace in front's registry by repository identity; the old one's watchers are stopped                                                                                                           |
| Checker (Problems)          | the run captures its workspace and drops a late answer; disposal cancels it and clears Problems                                                                                                                  |
| Language servers            | a request's answer for a closed or changed document is a `StaleResultError`; diagnostics from a server no longer the manager's are ignored                                                                       |
| Explorer listings           | each answer must match the entry and generation it was asked for; the old roots' entries are forgotten                                                                                                           |
| Search                      | aborted by a newer query and by the workspace's signal; the native search is cancelled                                                                                                                           |
| Terminals                   | each launch has a generation; messages of another launch are dropped; a launch that finishes after its session was closed is killed; a switch detaches views, the workspace's TerminalService keeps its sessions |
| Filesystem watcher (native) | the old watcher ends before the new one starts; batches carry their root and generation                                                                                                                          |

**Ownership.**

| Owner                        | Owns                                                                                             |
| ---------------------------- | ------------------------------------------------------------------------------------------------ |
| Workspace manager            | which workspace is open; creating and closing contexts; the order of a switch; generations       |
| Workspace context            | identity, folders, generation, lifecycle state, services, cleanups given to it                   |
| Git registry (per workspace) | repositories, `.git` watchers, polling, the active repository, the list remembered for it        |
| Workspace disposal           | stopping the checker, clearing Problems (terminals are detached, not closed: see Terminal)       |
| The window (`App.tsx`)       | its UI state, reset on the same switch: documents, editor views, tabs, Explorer, panels          |
| LSP manager                  | servers per workspace folder; follows the Explorer's roots (folders removed: their servers stop) |
| DocumentService              | document content -- unchanged; nothing here holds content                                        |

**Git.** One registry per workspace. It restores what was remembered for that workspace (`yavin.git.repos:<WorkspaceId>`) and opens each of its folders' own repositories; the active repository is the one remembered for that workspace, else a folder's. Leaving closes every repository, stops its watcher and drops its shared commit graph; what was remembered is kept for next time, so A → B → A brings back A's repositories and the one chosen. The list every folder shared before (`yavin.git.repos`) is adopted by the first workspace opened after the upgrade and then removed. Watcher events, guarded operations, cloning and the commit graph resolve the workspace in front (`currentGit()`); the AI Git tools take the registry of the workspace they were made for, with no global default. The commit hover card caches per repository.

**Terminals.** The shells belong to the workspace, but outlive a switch (TERMINAL-03). The terminal panel is remounted per workspace, so its views detach from A's sessions and the next folder gets its own. A's TerminalService keeps A's sessions running, and A → B → A finds them again, replayed. They end when the window does (reload or exit) or when closed. See [Terminal](#terminal).

**Documents and editors.** Leaving a folder with unsaved changes asks first; the documents, editor views and tabs are reset, and A's tabs and Explorer state are restored from the session when A is opened again. Unsaved content is not kept across a switch yet.

**Performance** (development machine, UI fixture): closing a workspace takes 16-83 ms (Git registry, checker, terminals, Problems), making the next under 1 ms; Git discovery, listings and language servers then continue without blocking the window.

**Persistence boundary.** Where each kind of state belongs -- today and for the modules that build on this one:

| Kind      | Examples                                                                                | Where                                                               |
| --------- | --------------------------------------------------------------------------------------- | ------------------------------------------------------------------- |
| Global    | theme, keybindings, editor and panel preferences                                        | user settings / browser storage, application-wide                   |
| Machine   | recent folders, trusted folders, shell detection                                        | Yavin's user-data directory (`session.json`, trust file)            |
| Workspace | Git repositories and selection; later workspace configuration                           | keyed by `WorkspaceId` in user data (`yavin.git.repos:<id>`)        |
| Folder    | shareable project configuration (later)                                                 | `.yavin/` in the folder, when a module needs it                     |
| Session   | open tabs, active tab, editor positions, Explorer snapshot, side bar and panel (IDE-06) | user data, per workspace (`session.json`)                           |
| Runtime   | shells, language servers, watchers, running checkers, pending requests                  | never persisted; ended with the workspace (shells: with the window) |
| Document  | editor content                                                                          | DocumentService; recovery (M04) for interrupted saves               |
| Secret    | API keys, tokens, passwords                                                             | the OS credential store; never in `.yavin/` or session files        |

**`.yavin/`.** Not created by W1. When it is, it holds only what is meant to be shared with the project and is safe to commit (workspace configuration, working-set and changeset metadata). Private session state -- unsaved content, terminal output, AI conversations, Git selection -- stays in Yavin's user-data directory by default, so it cannot end up in a repository. Secrets are never written to either.

**Multi-root.** The manager, identity and Git registry take several folders (each folder's repository is opened; all belong to one `WorkspaceId`), and language servers already run per folder. The window itself opens one folder today; there is no UI to add a second.

**Not yet** (later modules): suspending a workspace so A → B → A keeps A's runtime alive; unsaved content kept across a switch (layout and editor positions: see Session / Window); `.yavin/` project metadata; an `ActiveResourceContext` resolving the targets of commands (today commands resolve the workspace in front through `workspaces.current()`); AI conversations, agent runs and changesets (none exist yet; the AI Git tools are already bound to one workspace). The Output channels are application-wide logs.

**Invariants**

1. No project-specific service is application-global: each belongs to one workspace context.
2. A workspace is fully closed before the next one is created.
3. Work that finishes after its workspace closed changes nothing.
4. What a workspace remembers is stored under its own identity, never shared with another.
5. The window is never left with one workspace's UI over another's services.

## Session / Window

IDE-06 makes the session's boundary and lifecycle explicit. **Session remembers UI/workspace arrangement; it does not own subsystem runtime state.** A workspace is what is open (folders, filesystem, Git, Problems, LSP, tasks, debugging); a session is how the user left it.

```text
Application
 └─ Window ("main" -- the only one)
     ├─ Session (services/workspaceSession.ts; the window's coordinator in session.ts)
     │    files (references), the active one, where the editor was in each,
     │    the Explorer's snapshot, side bar and panel visibility
     │        ▼ persisted by
     │    native session.rs → session.json (atomic, versioned, set aside when unreadable)
     └─ Workspace (WorkspaceManager, see Workspace lifecycle)
          DocumentService · Explorer · TerminalService · TaskService · DebugService
          Git · Problems · LSP · Settings · Trust
```

**Ownership.**

| State                                            | Owner                                                | Session holds                                              |
| ------------------------------------------------ | ---------------------------------------------------- | ---------------------------------------------------------- |
| Open editors, order, the one in front            | the window's tabs                                    | the files (paths, matched by `ResourceId`), the active one |
| Where the editor was in a file                   | `EditorViews` (the engine's view state per document) | a plain cursor/selection/scroll record per file            |
| Editor groups                                    | none: there is one editor group                      | nothing                                                    |
| Explorer expansion, selection, focus, scroll     | the Explorer store (`explorerStore.ts`)              | a snapshot it is seeded from                               |
| Side bar view and visibility, panel visibility   | the window                                           | `layout` (visibility and which view only)                  |
| The panel's view (Problems, Terminal...)         | the panel (`yavin.panel.view`)                       | nothing                                                    |
| Terminal layout, profiles                        | the terminal (`terminalSettings`, by `WorkspaceId`)  | nothing                                                    |
| Terminal sessions, PTYs, output                  | TerminalService and the native side                  | nothing: never persisted                                   |
| Document content, dirty and untitled text        | DocumentService                                      | nothing                                                    |
| Tasks, debug sessions, breakpoints               | TaskService, DebugService, the breakpoint registry   | nothing                                                    |
| Problems, Git, language servers, settings, trust | their owners                                         | nothing                                                    |

**Lifecycle.** `created → restoring → active ⇄ saving → disposing → disposed`, and no other move (`canMoveSession`); one explicit state replaces the window's former `restoring` flag. The window has one current session at a time (`windowSessions`); beginning another first takes the current one's snapshot -- before the window is cleared for the next workspace -- and disposes it. Identity is the session's generation and its `WorkspaceId` (never a path).

**Restore pipeline** (startup, Open Folder, the recent list):

1. read the session file (`read_session`); the native side has already set aside an unreadable or newer file;
2. resolve the workspace (`open_workspace`), and its `WorkspaceId`;
3. `windowSessions.begin(...)`: the saved record, only if it is this workspace's (`savedFor`: folder however spelled, and the `workspaceId` it was written with, when it has one);
4. `restore(work)`: the workspace is created (`loadWorkspace` → WorkspaceManager), the Explorer store is seeded with the snapshot, the files are opened through DocumentService (missing ones skipped, as before), where the editor was in each is handed to `EditorViews` (the editor restores it when it shows the file), and the side bar and panel are shown as they were;
5. `active`: from here changes are saved.

`work` receives `live()`: false once another session began or this one was disposed. Every asynchronous step checks it (and the workspace revision) before applying, so a slow restore of A never puts A's tabs, views or layout into B. Nothing is saved while a session restores, so the empty window it passes through is never written over its record -- including when a second switch overtakes the first, which the shared flag did not prevent (the first switch's end could unlock saving while the second still restored).

**Snapshot** (`snapshotSession`): serializable data only -- `folder`, `workspaceId`, `files` (disk files, one per `ResourceId`, at most 50), `active`, the Explorer snapshot, `views` (`file`, `line`, `column`, optional `anchorLine`/`anchorColumn`, `topLine`, `topDelta`, `scrollLeft`) and `layout` (`sidebarView`, `sidebarOpen`, `panelOpen`). Never a handle, process id, PTY, terminal output, React or Monaco object, listener, promise, DAP connection or task execution; the engine's view state is reduced to those numbers.

**Persistence** is the existing native session file, unchanged in mechanism: written whole and atomically (an interrupted write leaves the last complete file), versioned (`version: 1`; the new fields are optional, so files from before IDE-06 read as they are and an older Yavin ignores them), an unreadable or truncated file moved aside to `session.json.corrupt-<ms>.bak`, one from a newer Yavin moved aside and never overwritten, unknown fields ignored, every list capped, and a view of a file that is not open dropped. A corrupt session never stops startup: the window opens as on a first run. The renderer validates what it reads once more (`asSession`).

**Saving.** A change the session remembers (tabs, the active tab, the Explorer, the side bar, the panel) marks it dirty; it is written after 400 ms of quiet, the last state winning, and the native side skips a write that changes nothing. The cursor and scroll mark nothing: they are taken whenever a snapshot is made, and when the window goes (`pagehide`: marked and flushed). No write blocks the window.

**Documents.** The session references files; DocumentService opens them, as any file. Untitled and proposed documents are not in the session. A dirty document's text is not kept across a restart or a switch (there is no hot exit yet): leaving a folder and closing the window both ask before discarding unsaved changes, and a restored file is the file on disk -- the session never claims otherwise. Local Git's snapshots can record unsaved text (LG-02), but nothing restores it into an editor yet.

**Terminals.** Terminal attachments are the terminal's own: TerminalService keeps a workspace's sessions for the life of the window (A → B → A finds them), and `terminalSettings` keeps the layout per `WorkspaceId` (TERMINAL-07). The session stores nothing of them. After a restart there are no old shells to attach to; opening the panel starts terminals by the terminal's rules, never a pretend old one.

**Tasks and debugging.** Not session state. A task or debug session running when Yavin exits is ended with it, and nothing restores it as running: the services start empty. Breakpoints are kept per workspace for the life of the window (IDE-05), not in the session.

**Windows.** Yavin has one window (`main`) and one session at a time. There is no window id because there is no second window to isolate from; a multi-window model is a later module.

**Not yet.** Hot exit (unsaved and untitled content across restarts), editor groups, persisted breakpoints, several windows.

## Extensions

**Processes.** No extension can start a process (no `child_process`, no broker). The EXT-33 threat model and design for a narrow, brokered process capability, pending approval and not implemented, is [PROCESS_CAPABILITY_DESIGN.md](PROCESS_CAPABILITY_DESIGN.md).

IDE-07 laid the extension contracts (manifest, registry, contributions, storage, trust). IDE-08 makes extensions a platform: their code runs in a separate extension host process, reaches Yavin only through a typed message protocol, and contributes to the IDE's own registries -- commands, views, menus, settings, language features, decorations. It is not a marketplace and not a second application architecture; Yavin's services stay the owners of everything an extension touches.

```text
 <app local data>/extensions/<folder>/          (+ repo extensions/samples, debug builds only)
   yavin-extension.json, extension.js
        | native extension_service.rs: the inventory's one copy per id (EXT-02);
        | extensions.rs: manifests, and a load's code from that copy, contained, <= 2 MiB
        v
 +--------------------------- Yavin window (renderer) ---------------------------+
 | ExtensionRegistry (window) -- manifests, identity, enabled, dependencies,     |
 |   |                           contribution indexes                            |
 |   +- settings ---------> SettingsRegistry          (owner: Settings)          |
 |   +- commands, keys ---> CommandRegistry           (core first, then ext.)    |
 |   +- views, containers, menus -> Activity Bar / side bar / panel / menus      |
 | ExtensionHostManager (per workspace) -- generations, crashes, restart, trust  |
 |   +- ExtensionHost (one generation) -- lifecycle, capability dispatcher,      |
 |        |                               ownership checks, pending requests     |
 |        +- ExtensionWindow adapter --> DocumentService, editor (no Monaco),    |
 |        |                              read_file_content (workspace-relative)  |
 |        +- ProviderRegistry / DecorationStore --> extensionMonaco.ts --> Monaco|
 +--------+----------------------------------------------------------------------+
          | ext_host_start (trust-gated) / ext_host_send / ext_host_stop
          | ext-host-message / ext-host-exit events, by session number
 +--------v------- native (extension_host.rs, ServerProcess Job Object) --------+
 | child stdin/stdout, Content-Length frames <= 1 MiB                            |
 +--------+----------------------------------------------------------------------+
 +--------v------- yavin-extension-host process (ide-plugin-host) --------------+
 | per extension: QuickJS runtime + context (memory limit, interrupt deadlines)  |
 |   bootstrap.js (the `yavin` API) -- extension.js                              |
 | every outgoing message stamped with extensionId, workspaceId, hostGeneration  |
 +-------------------------------------------------------------------------------+
```

**Runtime decision (audit).** The candidates were weighed against the requirement that third-party code cannot reach the window, the native commands, the filesystem, the network or processes:

| Candidate                                        | Verdict                                                                                                                                                                                                                     |
| ------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| In the window (IDE-07)                           | Rejected for third-party code: the same realm as React, `__TAURI_INTERNALS__` and the DOM; the CSP forbids it anyway.                                                                                                       |
| Web Worker                                       | Rejected: same origin, `fetch`/WebSocket available; the CSP would need `blob:`/`worker-src`; no memory limit, and no hard stop of a hung script short of killing the worker.                                                |
| Electron utility process                         | Not applicable: Yavin is Tauri.                                                                                                                                                                                             |
| Node.js child process                            | Rejected: full `fs`, `net`, `child_process` unless a policy layer is bolted on; a Node runtime to ship.                                                                                                                     |
| Wasmtime (the old `ide-plugin-host` placeholder) | Rejected for now: extensions would have to be compiled to WASM, or a JavaScript engine compiled to WASM run inside it -- QuickJS with an extra layer.                                                                       |
| **QuickJS (rquickjs) in a separate process**     | **Chosen.** No `std`/`os` modules (default features off): the engine has no file, network, process or timer API at all; a memory limit and an interrupt deadline per extension; a crash ends one process, never the window. |

**Security boundary -- what is isolated and what is not.**

- _Isolated by construction:_ extension code sees only the ECMAScript built-ins and `yavin` (from `bootstrap.js`). It has no module loading, filesystem, network, process, timers, DOM, Tauri IPC or Monaco. Each extension has its own QuickJS runtime and context: no shared globals. Its identity is not its to claim: the host stamps `extensionId`, `workspaceId` and `hostGeneration` on everything it sends (`__yavin_send` is captured and deleted before extension code runs).
- _Limited:_ memory per extension (64 MiB default), a deadline per load (5 s) and per call (2 s) enforced by the interrupt handler -- a hung or greedy extension fails with an error, the host and the others carry on. Yavin bounds pending requests (256), waits per kind (command 30 s, view 5 s, provider 1.5 s, activation 10 s), messages (1 MiB), notifications (20 per extension), view rows (1000, 3 levels).
- _Mediated:_ every capability is a method on Yavin's side that checks ownership (an extension registers only its own contributed commands and views, and providers under its own id) and scope (documents by URI inside the workspace, files workspace-relative, its own settings, its own storage).
- _OS sandbox (since EXT-10):_ the host process runs in a Windows AppContainer with no capabilities, in a job of its own ([EXT-10](#extension-os-sandbox-and-resource-governance-ext-10)); before EXT-10 it ran with the user's rights. Cancellation means Yavin stops waiting; a pending promise inside the host is not interrupted (a running call is, by its deadline, and one QuickJS cannot interrupt ends the process: EXT-10's watchdog).

**Protocol** (`protocol.rs`, `protocol.ts`). JSON, one message per Content-Length frame, at most 1 MiB. Yavin to host: `init` (identity, limits), `load` (code filled in natively from the extension's folder), `unload`, `request`, `response`, `event`, `shutdown`. Host to Yavin: `ready`, `loaded`, `unloaded`, `request`, `response`, `log`, `error`. Every extension message carries `extensionId`, `workspaceId`, `hostGeneration`, and requests and responses a `requestId`. Both sides refuse a message of another workspace or generation (stale), malformed, oversized, of an unknown type or with an invalid id; each refusal is logged, and a host sending too many malformed messages is ended.

**Hosts, workspaces, generations** (`manager.ts`, `host.ts`). The manager is the workspace's (`WorkspaceServices.extensions`); disposing the workspace disposes it and its host. Host generation = workspace generation × 1000 + n. Switching A → B ends A's host before B's starts (natively too, in `enter_workspace`); late messages of A carry A's generation and are refused, and an activation of A still pending is rejected and leaves nothing behind. Lazy: no process runs until an extension must activate (its command, its view, an activation event); restart and reload start lazily too -- at once only to fill a view on screen.

**Crashes.** A host exit Yavin did not ask for fails everything pending (`HostCrashed`), marks its extensions failed, and removes every run-time contribution (command handlers, views' rows, providers, decorations). The next use makes a new generation. Three crashes within 60 s hold extensions off until Restart (`HostCrashedRepeatedly`).

**Trust, and limited mode (FEXT-4.3).** An untrusted folder is **limited mode**, not a blanket refusal: an extension whose manifest declares `capabilities.untrustedWorkspaces` runs there, and nothing else does. The declaration is read natively, from the manifest in the inventory's own copy (`HostCopy::untrusted_workspaces`), never from the renderer. `copy_of` refuses the load of every copy that does not declare it and `allow` refuses its every request, so a host started in an untrusted folder is an empty sandbox unless something declares its way in; `ext_host_start` itself is therefore not gated on trust. What limited mode never opens, whatever is declared, is a **secret**, a **program** (`process.runFilter`) or a **contained server** (`process.callServer`): those still need the folder trusted. The window keeps a `limited` flag separate from `heldBy` -- the two clear differently, and `held` saying extensions are off while code is running would be a lie the view cannot see through -- and makes no host at all when nothing enabled declares the capability. Revoking trust ends the host at once, including the code of an extension that declares it (loaded under a trust since withdrawn); it activates again, lazily, in the next host. Granting trust ends limited mode, lets extensions activate on their next event, and refills views on screen.

**API v2** (`api.ts`, implemented by `bootstrap.js`; `EXTENSION_API` = 2.0.0; API 1 extensions are incompatible):

| Namespace   | Surface                                                                                                                                                      |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `commands`  | `registerCommand` (own contributed commands), `executeCommand` (extension commands)                                                                          |
| `window`    | `showInformationMessage`/`Warning`/`Error`, `createOutputChannel`                                                                                            |
| `workspace` | `getWorkspaceFolder`, `getConfiguration(<own id>)`, `onDidChangeConfiguration`, `fs.readFile`/`exists` (workspace-relative paths only; no write, no listing) |
| `views`     | `registerView` (own views; rows: label, description, tooltip, command, children)                                                                             |
| `documents` | `get`/`getText`/`all` by URI inside the workspace, `onDidOpen`/`onDidChange`/`onDidClose`                                                                    |
| `editor`    | `activeEditor`, `openLocation`, `setSelection`, `revealRange`, `setDecorations` (a fixed set of styles), `onDidChangeActiveEditor` -- never Monaco objects   |
| `languages` | completion, hover, definition, references and document symbol providers -- separate from LSP, merged by Monaco, cancellable and timeout-bounded              |
| context     | `extensionId`, `extensionPath`, `workspaceFolder`, `environment`, `globalState`/`workspaceState` (mementos), `subscriptions`, `log`                          |

Not exposed: network, processes, shells, terminals, tasks, debugging, Git, LSP internals, secrets, arbitrary filesystem access, React, Monaco, Tauri IPC.

**Contributions** (manifest v2). `commands`; `keybindings` (CommandRegistry precedence: Yavin's own, then extensions in order of id; conflicts reported, never taken); `configuration` (SettingsRegistry); `viewsContainers.activitybar` (an Activity Bar tab); `views` (`sidebar` in the Extensions side bar, `panel` as a bottom panel tab, `container` in its Activity Bar container); `menus` (`commandPalette`, `view/title`, `editor/context`, `explorer/context`; `when` limited to `resourceExtname == .ext` and `resourceLangId == id`); `extensionDependencies`.

**Dependencies.** Validated by the registry: a missing, disabled or circular dependency makes the extension _unavailable_ with the reason (shown in the Extensions view; `DependencyFailed` on use). Activation follows `activationOrder` -- dependencies first, depth-first in declared order, deterministic.

**Reload.** Ends the host, re-discovers the installed extensions (the registry replaces by id: nothing duplicated), and starts lazily again.

**Lifecycle reconciliation (EXT-05).** One owner per fact; nothing else keeps its own copy:

| Fact                                                    | Owner                                                                     | Followed by                                   |
| ------------------------------------------------------- | ------------------------------------------------------------------------- | --------------------------------------------- |
| what is installed, its active version and folder        | the native inventory (`extension_service.rs`, EXT-02)                     | the registry (discovery), the host's `load`   |
| enabled / disabled                                      | the inventory's `disabled` list; the registry mirrors it for the window   | the host, the declarative store               |
| a manifest's validity, dependencies                     | `ExtensionRegistry` (`registry.ts`: `unavailable`)                        | the host                                      |
| the process, its generation, crashes, held              | `ExtensionHostManager` (`manager.ts`)                                     | --                                            |
| an extension's runtime state, its activation            | `ExtensionHost` (`host.ts`: `running`)                                    | the Extensions view                           |
| commands' handlers, views' rows, providers, decorations | `ExtensionHost` (and `ProviderRegistry`, `DecorationStore` by owner)      | the editor, the views                         |
| colour themes, snippets                                 | `DeclarativeContributions`, from the registry's snapshot (EXT-04)         | `editor/declarativeMonaco.ts`, the theme list |
| trust                                                   | the native gate (`ext_host_start`) and the renderer's check at activation | the manager (revoked: the host ends)          |

The host reconciles on every registry change, and on demand (`reconcile()`, the manager's too): for each extension it runs, it compares that with the registry. One that is uninstalled, disabled, replaced by another version (a new registry entry), or unavailable because of its dependencies is retired: deactivated (3 s), its code unloaded from the host, its contributions removed -- and only then may its next version, or it again, activate (`activate` waits for a retirement). An extension being retired is retired once, so repeated runs change nothing and converge. Nothing activates that is not in the registry, enabled, available and, for code, trusted -- and the registry holds only copies the inventory chose and the renderer validated; the host loads code only from that copy's folder (`host_copy`), so a missing, broken or tampered installation never loads.

| Transition                       | What happens                                                                                                                                                                        |
| -------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| startup, a workspace opening     | discovery fills the registry from the inventory; extensions activate lazily on their events (the manager remembers startup and workspace events for a later host)                   |
| install / update                 | the registry adds or replaces the entry; reconciliation retires the old version before the new one can activate                                                                     |
| disable / uninstall              | reconciliation retires it; the declarative store drops its themes and snippets (an editor showing its theme falls back to Yavin Dark)                                               |
| a dependency disabled or removed | the extensions that need it are retired; they say why if used                                                                                                                       |
| activation fails                 | its contributions are removed and its code unloaded; it stays failed in that host generation (no retry, so no loop); a new host (Restart, a crash's next use) tries once more       |
| the host crashes                 | pending requests reject (`HostCrashed`), running extensions are marked failed and cleared; a new generation starts on next use; three crashes in 60 s hold extensions until Restart |
| restart, reload                  | the host ends; a new generation starts from the registry, so nothing is registered twice                                                                                            |
| workspace switch or close        | the old workspace's manager and host end (natively too: `stop_all`); their late messages fail the generation check                                                                  |
| a folder disappears or breaks    | the next listing reports it (fallback to the previous copy, or broken: EXT-02); the registry drops it and reconciliation retires it; a `load` from a missing folder fails           |
| trust revoked                    | the manager ends the host; nothing with code activates until trust returns                                                                                                          |

**The host's output.** What the host process writes to stderr (a panic, a runtime error) is passed on natively as `ext-host-log` -- at most 200 lines per host, each at most 1,000 characters, then one notice -- into the Extension Host output channel; a crash's reason ends with its last line.

**Ownership.**

| Owner                                           | Owns                                                                                               |
| ----------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| ExtensionRegistry (`registry.ts`)               | known extensions, validation, enabled state, dependencies, contribution indexes                    |
| ExtensionHostManager (`manager.ts`)             | per workspace: the current host generation, crash accounting, restart and reload, trust            |
| ExtensionHost (`host.ts`)                       | one generation: lifecycle, the capability dispatcher, pending requests, views' rows                |
| CommandRegistry (`commandRegistry.ts`)          | the window's commands, core and extension, and shortcut precedence                                 |
| ProviderRegistry, DecorationStore (`window.ts`) | extensions' language providers and decorations, by owner; Monaco reads them (`extensionMonaco.ts`) |
| Native (`extension_host.rs`, `extensions.rs`)   | starting and stopping hosts (trust-gated), reading code from the inventory's folder, contained     |
| `ide-plugin-host`                               | the process: QuickJS runtimes, the API (`bootstrap.js`), identity stamping, limits                 |
| `App.tsx`                                       | wiring only: the ExtensionWindow adapter, panels, menus                                            |

**Storage** is unchanged from IDE-07: `globalState` and `workspaceState` per extension, versioned records, 64 KiB, corrupt records kept aside. The host gets a snapshot at activation; writes go through `storage.update`.

**Packaging.** The host ships with Yavin as a bundle resource, as the search tool does: `src-tauri/resources/extension-host/yavin-extension-host(.exe)` (built, never committed), put there by `scripts/build-extension-host.mjs`, which the Tauri build runs first (`beforeBuildCommand`, release; `beforeDevCommand`, debug) -- an installer cannot be built without it. Installed, Yavin looks only at `<resources>/resources/extension-host/`; a development build looks beside its own executable (the Cargo target folder), then in the source tree's resource folder; `YAVIN_EXTENSION_HOST` overrides both in a development build only -- a release build never reads it (`host_candidates`, unit-tested; EXT-06). A missing host is `HostUnavailable`, naming where it looked; the IDE is otherwise unaffected.

**Tests of the real host.** Three levels, none with a stand-in for the host:

| Level                                                                       | What runs                                                                                                                                                                                                                                                                                                                                    |
| --------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The process (`crates/ide-plugin-host/tests/host.rs`)                        | the built binary over its framed protocol: boundary (no fs/net/process/timers, no shared globals, no identity forgery), limits, stale/malformed/oversized messages, disposal, shutdown, the sample, performance budgets                                                                                                                      |
| Yavin's native layer (`src/extension_host_real_tests.rs`)                   | `ExtHostSessions` -- the code the commands run -- with the built binary and code read natively from extension folders: the Hello World sample from start to shutdown, a missing host, a crash and a restart, a malformed handshake, an activation failure, a hung command, stale generations, closing the workspace, load containment        |
| The installed application (`tests/real`, `npm run test:real-host`, Windows) | the release MSI built with a test identifier (`com.yavin.ide.e2e`: its own profile), extracted (`msiexec /a`), launched and driven through WebView2's DevTools protocol: the packaged host found and run as Yavin's child, Hello World end to end, a failing extension, a crash and Restart, A → B → A, a missing host, exit ending the host |

The renderer's own tests (`extensions.test.ts`, the UI suite) run the real `bootstrap.js` in an in-process double of the host; they test Yavin's side of the protocol, not the process.

**Performance** (debug build, development machine): host startup 34 ms; the sample's load and activation 14 ms; command, view and provider round trips in the host p95 2.2 / 0.8 / 1.0 ms; shutdown 4 ms; discovering 200 manifests 42 ms; a command through the manager (in-process host) p95 0.2 ms. Budgets are asserted in `tests/host.rs` and `extensions.test.ts`.

**Not yet.** OS sandboxing of the host process (the marketplace is IDE-09, below), remote extensions, network or process capabilities, file writes, webviews.

## Extension Marketplace

IDE-09 is the user-facing side of extensions: a searchable marketplace, installed and recommended extensions as cards, an extension's page, and Install / Update / Enable / Disable / Uninstall. It adds no second registry, storage, settings or command system: what is installed is the ExtensionRegistry's, extension state is IDE-07's storage, marketplace settings are SettingsRegistry definitions, palette commands are the window's CommandRegistry.

```text
                    Extensions UI (ExtensionsPanel, ExtensionCard, ExtensionDetails)
                         │ subscribes to: registry · host manager · marketplace · installer
                         ▼
              ExtensionMarketplaceService (window)  -- typed errors, compatibility, updates
                         │
                 ExtensionMarketplaceProvider (interface)
                    /                          \
       YavinRegistryProvider               LocalMarketplaceProvider
       (static index over HTTPS,            (test catalog: unit/UI tests,
        fetched natively)                    offline development only)
                    \                          /
                     createIndexProvider: strict index reader, search, pagination, cache
                           │  normalized MarketplaceExtension
                           ▼
                   ExtensionInstaller (window)
                           │  extensions_stage → validate manifest → extensions_commit → finish
                           ▼          (native: download, SHA-256, archive checks, unpack, swap)
                  ExtensionRegistry (window) ── the source of truth for "installed"
                           │  host follows the registry: disabled / removed / replaced → stopped
                           ▼
                  ExtensionHost (workspace) ── yavin-extension-host process (QuickJS)
                           │
                           ▼
                   the extension's code
```

**Ownership.**

| Owner                                             | Owns                                                                                                   | Does not                                        |
| ------------------------------------------------- | ------------------------------------------------------------------------------------------------------ | ----------------------------------------------- |
| `ExtensionMarketplaceService` (`service.ts`)      | the current provider, typed failures, compatibility answers, the list of available updates             | install, run code, know what is installed       |
| Providers (`indexProvider.ts`, …)                 | talking to one marketplace and normalizing its answers; their metadata cache                           | download or unpack packages, touch the registry |
| `ExtensionInstaller` (`installer.ts`)             | version choice, package validation, putting packages in place, rollback, uninstall, operation progress | run code; keep its own "installed" list         |
| Native (`marketplace.rs`, `extension_package.rs`) | the network policy, downloads, checksums (from the registry's index), archive validation, unpacking    | decide what to install                          |
| Native inventory (`extension_service.rs`)         | what is installed, its copies and origin, enabled state, operations, recovery (EXT-02)                 | run code; trust the renderer's id or folder     |
| `ExtensionRegistry`                               | the window's view of the inventory: validated manifests and enabled state (the Extensions view)        |                                                 |
| `ExtensionHost` / manager                         | running extensions; it follows the registry                                                            |                                                 |
| Session                                           | nothing of the marketplace (IDE-06 boundary): only which side-bar view was open                        | remember searches, installs or runtime state    |

**The real marketplace: Yavin's registry.** Open VSX was considered and rejected as the install source: it serves VS Code extensions (`.vsix`, Node.js, the `vscode` API), which Yavin's QuickJS runtime and API 2.0 cannot execute. Since EXT-03 it can be browsed as a second provider, its extensions shown as incompatible (below). Yavin's registry is a static, versioned index plus packages, built from `registry/catalog.json` and extension sources by `scripts/build-registry.mjs` (deterministic packages: the same sources always give the same SHA-256; `--check` verifies the committed registry is current; a published version is immutable -- the generator refuses to write a version whose package differs from the one the committed index publishes, so changed content always gets a new version, and a published version's source is kept as it was), and served as files over HTTPS -- by default from Yavin's public repository (`https://raw.githubusercontent.com/salmanwnl44/Yavin-Rust-1/main/registry/`), which needs no server, account or authentication. A self-hosted registry of the same format is a URL in Settings. The provider interface takes others without the UI changing: Open VSX (EXT-03) is one.

**Registry index (schema 1).** `name`, `categories`, `recommended`, and per extension: id (`publisher.name`), display name, publisher display name, description, categories, tags, icon/readme/changelog paths, repository, license, kind (`code`/`declarative`), activation events, a contributions summary, and versions -- each with its engine range, publication date, package path, size and SHA-256. The reader is strict: an entry whose id is not its publisher.name, a version without a valid checksum, a path leaving the registry, are dropped (with why); an unknown schema is refused. No metadata is invented: downloads and ratings are shown only if a provider publishes them (Yavin's registry does not).

**Search** runs over the index: every word must match (id, name, tags, categories, publisher, description; ranked), category and compatible-only filters, pages of 20. The view debounces typing (300 ms), aborts the request in flight when a newer one starts, and drops any answer but the latest's (`search.ts`).

**Installing** (`ExtensionInstaller`, then the inventory): the newest version this Yavin can run (or one chosen on the extension's page) → compatibility checked before anything is downloaded → the provider names the package → natively (`extensions_stage`): an install operation is recorded and given its own staging folder; the registry's own `index.json` is read and must give the same package path, size and SHA-256 the renderer named; the package is downloaded, checked against them, validated and unpacked there; its manifest must be the id and version asked for → its manifest validated in the renderer (`readManifest`) → the installed version taken out of the registry (its host stops it) → `extensions_commit` → registered → `extensions_finish` keeps it, or, if registering failed, rolls back. No extension code runs while installing.

### Open VSX, browse only (EXT-03)

Open VSX is a second marketplace provider, chosen in Settings › Extensions › Marketplace (`extensions.marketplace.source`: `yavin` | `openvsx`, user scope only) or from the Extensions view's ⋯ menu. Its address is `extensions.marketplace.openVsxUrl` (default `https://open-vsx.org/`; a private mirror is any Open VSX server's base URL). One provider is browsed at a time; the results header, the search box and an extension's Information tab ("Source") name it. Open VSX lists **VS Code extensions**: Yavin installs what it supports of them -- their themes and snippets (EXT-04), languages, grammars, and their code, run in the sandbox through the VS Code compatibility layer ([EXT-25](#open-vsx-compatibility-vs-code-extensions-code-languages-and-grammars-ext-25)).

| Part                                          | Does                                                                                                                                        |
| --------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------- |
| `openVsxProvider.ts`                          | the provider contract: search (pages of at most 50 → `offset`/`size`), details, versions, readme/changelog, icon; validates every answer    |
| `openvsx.rs` (`marketplace_openvsx`, `_icon`) | builds and percent-encodes every URL from the registry's base; fetches under the marketplace policy; reads a version's package for installs |
| `marketplace.rs`                              | the policy for both providers: HTTPS, bounded size and time, redirects, content types, `429`                                                |

**API used** (from Open VSX's OpenAPI document, `/v3/api-docs`, checked 2026-10-18; all GET, no authentication): `/api/-/search` (`query`, `category`, `offset`, `size`), `/api/{namespace}/{extension}` (its record, `allVersions`), `/api/{namespace}/{extension}/{version}` (a version, its `files`), `/api/{namespace}/{extension}/versions`. Namespaces and names are looked up case-insensitively; Yavin folds them to its id rule and keeps the published spelling (`PKief`) for display and requests. An entry whose id is not a Yavin id, or whose fields are not what Open VSX documents, is left out; ratings, download counts and the verified flag are shown only as published.

**Trust boundary.** The renderer sends typed requests, never URLs; the native side encodes each segment and value. A URL that an answer names (a package, its `.sha256`, a readme, an icon) is used only when it is inside the registry's base -- or, for open-vsx.org alone, on its file host `openvsx.eclipsecontent.org`, where its `/file/` links redirect (`302`, verified). A mirror's files must stay on the mirror. Metadata answers are at most 4 MiB and 30 s; a document 512 KiB; an icon 256 KiB and must be a PNG.

**Compatibility.** _Superseded by EXT-25: a listing is "Not verified" until installed, and categories no longer refuse anything._ As EXT-03 had it: every Open VSX version is a VS Code package (`packageFormat: "vsix"`). Its record's categories decided what the view offered: one listed under Themes or Snippets is installable, with the note "A VS Code extension: Yavin installs only its colour themes and snippets; its code never runs."; one listed under neither is Incompatible -- "It is a VS Code extension with no colour themes or snippets …" -- and never downloaded; a search entry (no categories) is installable, and the installer reads its record before downloading anything. The package decides in the end (EXT-04). Recommendations, categories and update checks are empty (Open VSX has no category list endpoint, and an installed extension is updated from where it came only once updates track origin).

**The install path** exists for the inventory's sake and is tested, though the view never offers it: a package source `openVsx` (registry, namespace, name; the version is the operation's). The native side reads that version's record, requires its namespace, name and version to be the ones asked for, takes `files.download` and `files.sha256` from it (checked as above), downloads the package within the package limit (Open VSX publishes no size), and requires its SHA-256 to equal the published one before the archive is validated and handed to the inventory (EXT-02): the staged manifest must be the requested id and version, and the copy records `source: openvsx <registry>`. The package must be a VS Code package (a Yavin one served by Open VSX is refused), adapted as below.

**Checksums are integrity, not authenticity.** `files.sha256` is computed by the registry and served from the same place as the package: it proves the package arrived as the registry holds it. Its signature is checked too, under a key Yavin pins, before anything is staged ([EXT-09](#extension-signature-verification-and-package-trust-ext-09)).

**Errors.** `429` → "The extension marketplace is limiting requests; try again in N s." with the registry's `Retry-After` (open-vsx.org sends `x-ratelimit-limit: 10800`); unreachable or `5xx` → unavailable, with Retry; `404` → not found (a missing readme is no readme); a malformed answer → "sent something unexpected". Offline, browsing Open VSX fails like any marketplace; installed extensions are unaffected.

**Deferred.** Browsing both marketplaces at once with source badges (EXT-01 D2); categories, pre-release filtering and per-platform (`targetPlatform`) packages. Running VS Code extension code: done in EXT-25, without Node.js.

### VS Code packages: colour themes and snippets (EXT-04)

Yavin installs **colour themes and snippets** from VS Code extensions (`.vsix`, from Open VSX or a file). _Since EXT-25 it also installs their languages, language configuration and TextMate grammars, and runs their code in the sandbox ([EXT-25](#open-vsx-compatibility-vs-code-extensions-code-languages-and-grammars-ext-25)); what follows is EXT-04's part._ A VS Code package is never taken for a Yavin one: an archive's format comes from what it holds -- `yavin-extension.json` at its root (Yavin), or `extension.vsixmanifest` / `extension/package.json` (VS Code, the layout checked on open-vsx.org packages, 2026-10-18) -- and an archive with the marks of both is refused. Yavin's registry must serve Yavin packages and Open VSX VS Code ones; a file may be either.

```text
 package (download or file) → .staging/<op>/package.yvx
   → unpack (extension_package: names, links, Windows names, 5000 entries, 48/128 MiB, 100:1, 400-byte names, 120 s; EXT-30: a VS Code package's TargetPlatform)
   → format from contents ─ Yavin: yavin-extension.json as published
                           └ VS Code: vsix::adapt → a generated yavin-extension.json
   → staged → commit → finish (EXT-02: immutable store copy, inventory, rollback, origin)
```

**The adapter** (`src-tauri/src/vsix.rs`) reads `extension/package.json` and writes a Yavin manifest beside it -- typed, and only from what it checked:

| `package.json`                                           | Becomes                                                                                                  |
| -------------------------------------------------------- | -------------------------------------------------------------------------------------------------------- |
| `publisher.name`, `version`                              | the id, folded to Yavin's rule (must be the one asked for); the version (must be the one asked for)      |
| `contributes.themes` (`.json`)                           | `contributes.themes`: label, `uiTheme` (vs, vs-dark, hc-black, hc-light), path inside `extension/`       |
| `contributes.snippets`                                   | `contributes.snippets`: language id, path inside `extension/`                                            |
| a `.tmTheme` theme, product icon themes                  | not supported (listed)                                                                                   |
| `contributes.iconThemes` (`.json`, EXT-30)               | `contributes.iconThemes`: id, label, path inside `extension/`                                            |
| `languages` (language configuration), `grammars`         | not supported: Yavin decides each file's language itself, and its editor has no TextMate engine (listed) |
| `main`, `browser`, `activationEvents`, every other point | never run, never copied into the manifest; listed as not supported                                       |
| `extensionDependencies`, `extensionPack`                 | not installed (listed)                                                                                   |

Each path must resolve, by the archive's own name rules, to a plain file inside `extension/` of at most 1 MiB, or that entry is refused and listed. The generated manifest has no `main`, and a manifest with a `vsix` report and a `main` is invalid: nothing of a VS Code package can be loaded as code. Its `vsix` report -- published publisher and name, `engines.vscode`, whether it had code, what was installed, not supported and refused, and a fixed `signature: "not verified"` that only says the manifest itself makes no signature claim (what the package's signature was found to be is the inventory's record, EXT-09) -- is shown on the extension's page (a notice at the top, the full report under Requirements). A package with no usable theme or snippets is refused (`UnsupportedPackage`) and nothing changes.

**In the editor** (`services/extensions/declarative.ts`, `editor/declarativeMonaco.ts`). The files are read through `extensions_read_resource`: only from the copy the inventory chose for that id, contained in its folder, at most 1 MiB. Nothing in them is trusted.

- **Themes** (JSONC; `include` up to 3 deep, never outside the extension; the including file's keys win). Editor colours (`editor*`, `minimap*`, `scrollbar*`, `diffEditor`, `peekView*`, `input`, `list`, `focusBorder`, `widget`) are applied when they are valid colours; workbench colours (activity bar, side bar, tabs, terminal, status bar, …) are not the editor's and are listed. `tokenColors` scopes map to the editor's tokens by a fixed table (`comment`, `string`, `string.regexp`, `constant.numeric`, `keyword`, `keyword.operator`, `storage`, `entity.name.type`/`function`/`tag`, `variable…`, `punctuation`, …); the deepest scope wins, a later rule on a tie; scopes with no mapping are listed; `semanticTokenColors` for the token types the editor colours. A theme is a Monaco theme `yavin-ext-…` on its declared base, offered in Settings › Editor › Theme beside Yavin's two. Themes of one name from two extensions are told apart by extension.
- **Snippets** are completion items, offered only in documents of their own Yavin language (not every language sharing a Monaco tokenizer); bodies are Monaco snippet text, inserted as text.
- **Disable / uninstall** takes the extension out of the registry's snapshot, so out of these: its snippets stop, its themes leave the list, and an editor showing one falls back to Yavin Dark (the chosen theme is kept for when it returns). Order is by extension id, then as listed; there is nothing to conflict beyond names.
- What could not be applied -- an unreadable file, an include outside the extension, unmapped colours and scopes -- is listed on the extension's page ("Not applied").

**Signatures** are verified since EXT-09 ([below](#extension-signature-verification-and-package-trust-ext-09)); what this paragraph said before -- that the signed bytes were not specified and no Ed25519 implementation was available -- was settled there from the registry's source.

**Not supported at EXT-04** (code, commands, settings, keybindings, views, language configuration, new languages and TextMate grammars followed in EXT-25; file icon themes in EXT-30): debuggers, tasks, workbench colours, extension packs and dependencies.

**File icon themes (EXT-30)** (`services/extensions/iconThemes.ts`, `components/ui/FileIcons.tsx`). The `explorer.iconTheme` setting (user scope) chooses Yavin's own icons (`yavin`) or an enabled extension's theme (`ext:<extension id>:<theme id>`); a chosen theme whose extension is disabled or uninstalled shows Yavin's icons and stays chosen. The theme file and each icon are read through `extensions_read_resource` (the verified copy, contained, at most 1 MiB), the icon on first use. Invariants:

- **Data only.** No extension code: a theme applies with the extension's code never run.
- **Inside the package.** An icon's path resolves against the theme file's folder and must stay inside the package: no URL, drive, absolute path or `..` above its root (the native read contains it again).
- **SVG, as an image.** Only SVG icons are drawn, at most 256 KiB each, as `<img src="data:image/svg+xml,…">` built from the file's own text: an image never runs an SVG's scripts or loads what it links to. The CSP allows `img-src data:` only, as before.
- **Bounded.** At most 10,000 definitions, 50,000 names, 3,000 icons read at once.
- **As VS Code chooses.** For a file, its whole name, its extensions longest first, its language, the default; for a folder, its name (expanded or not, root or not), the default. The `light` variant first while the editor's theme is light.
- **Not shown.** Font-character and PNG icons, the high-contrast variant, `hidesExplorerArrows`; product icon themes.

### Extension security hardening (EXT-06)

**URLs and redirects** (`marketplace.rs`: `split_url`, `redirect`, `url_on`). Every URL Yavin fetches or follows -- a registry's base, a redirect's `Location`, a file an Open VSX answer names -- passes one strict parser, and is compared by its whole **origin** (scheme, host and port), never by its host alone:

| Refused                                                                                                         | Why                                                                                 |
| --------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------- |
| any scheme but HTTPS (HTTP to loopback only in tests)                                                           | no downgrade, on the first request or any hop                                       |
| credentials (`user@host`), IPv6 literals, empty or invalid DNS labels                                           | the host is what it looks like                                                      |
| a port that is not 1–65535, or a different port from the registry's                                             | another port is another server; the default port is the same origin (`:443` = none) |
| whitespace, control characters, backslashes                                                                     | no smuggled characters                                                              |
| a query or fragment (a registry base, a redirect, a named file)                                                 | no parameter injection; Yavin adds its own, encoded                                 |
| `.` / `..` segments, written or percent-encoded (`%2e`), encoded `/` or `\` (`%2f`, `%5c`), `//`, malformed `%` | a path that starts with a registry's base stays inside it                           |

Redirects are followed by Yavin, at most 3, each hop parsed and checked again. The allowed origins are the registry's own and, for `https://open-vsx.org` alone, `https://openvsx.eclipsecontent.org` (its CDN; another port, scheme or subdomain of it is not it). A mirror's files must be inside the mirror's base. Open VSX request paths and query values are built by `api_url`, each component percent-encoded. Nothing a user types is normalized into another origin: an input the parser does not accept is refused, not rewritten.

**The extension host's executable.** A release build starts only the host in its own resources: `YAVIN_EXTENSION_HOST` is read in development builds only (`host_candidates`), and no setting names the program. The host is started with no arguments (`ServerProcess::spawn(program, &[], …)`), so there is nothing to inject. Both are unit-tested.

**Permissions** were not modelled in EXT-06 -- every extension that ran could read the workspace's files and open documents, drive the editor and run other extensions' commands. EXT-07 adds the permission model: see _Extension permissions (EXT-07)_ below.

**A failed install step never leaves an extension Busy** (`extension_service.rs`). An operation belongs to this process while it is downloading (`running`) or waiting for its window (`waiting`, until `ABANDONED_AFTER`); one in neither has lost its owner to a failed step (a staging folder that could not be made, an inventory write that failed) and the next install or uninstall of that id ends it at once -- its own staging only, never an installed copy, never another id's operation. `begin` un-records an operation whose folder failed; `finish` and `settle` let go of an operation only after their write succeeded, so a failed rollback can be asked again rather than being ended with the wrong choice.

**Trust is decided by trust, never by text.** A hold is recorded with its kind (`ManagerSnapshot.heldBy`: `"trust"` or `"crashes"`) where it is made; `held` is only the message, and a crash's message can carry the host's last output -- an extension's words. The error code, Restart/Reload, granting trust and the Extensions view's label all read the kind. A native start refusal is recognized by its leading `TrustRequired:` code only.

### Extension permissions (EXT-07)

Least privilege, default deny, enforced natively. An extension may do what is its own; anything that reaches the user's data or another extension is an **optional capability** it must declare in its manifest and the user must allow -- for that very installed copy. The native side (`extension_permissions.rs`, `extension_service.rs`, `extension_host.rs`) is the boundary; the window shows and asks, and applies the same rules to what it runs itself (`permissions.ts`).

**Capabilities.**

| Kind      | Capability              | Allows (bridge methods, `host.ts`)                                                                                                                                                                                                                                                                                                                                                              | Limits the threat of                                                                                   |
| --------- | ----------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| optional  | `workspace.fs.read`     | `fs.readFile`, `fs.exists` (inside the workspace folder); `fs.findFiles`, `fs.cancelFind` (its own `<id>#find#n`, EXT-33 E0)                                                                                                                                                                                                                                                                    | reading the workspace's secrets (`.env`, keys, `.git/config`)                                          |
| optional  | `documents.read`        | `documents.all`, `documents.get`, `documents.getText`, `editor.active`; receiving the `documents.open/change/close` and `editor.active` events                                                                                                                                                                                                                                                  | reading open documents, unsaved text included, and what the user opens                                 |
| optional  | `editor.control`        | `editor.openLocation`, `editor.setSelection`, `editor.revealRange`                                                                                                                                                                                                                                                                                                                              | UI spoofing, nuisance                                                                                  |
| optional  | `commands.execute:<id>` | `commands.execute` of a command extension `<id>` contributes                                                                                                                                                                                                                                                                                                                                    | a confused deputy: driving another extension. Per target; never `*`; never needed for its own commands |
| optional  | `secrets`               | `secrets.get`, `secrets.store`, `secrets.delete` -- its own, done natively in the OS credential store, never passed to the window (EXT-13)                                                                                                                                                                                                                                                      |
| mandatory | (ownership)             | its own `commands.register/unregister`, `views.register/refresh/unregister`, `languages.register/unregister` (ids carry its id: checked natively too, `NotOwned`), `editor.setDecorations` (Yavin's fixed styles, its own key), `window.showMessage` (rate-limited), `storage.update` (`extension.storage`: its own storage only), `events.subscribe` (following is free; receiving is checked) | --                                                                                                     |
| internal  | (Yavin → extension)     | `activate`, `deactivate`, `command.run`, `view.items`, `provider.invoke`, events                                                                                                                                                                                                                                                                                                                | --                                                                                                     |

Evaluated and not offered: `extensions.interact` (no API reaches another extension except its commands: `commands.execute:<id>`), reading other extensions' or Yavin's settings (`settings.read`: an extension reads only its own contributed section, at activation and on `configuration.changed`; no API reads others'), and network, process, file-write or timers (none exist in the QuickJS environment). A method that is not in the table is refused natively (`UnknownMethod`): an API being available to the host is never a grant. A test reads the window's method table and fails until every method has a decision (21 today).

**The manifest.** `"permissions": {"version": 1, "request": ["documents.read", "commands.execute:acme.other"]}`. Version 1 only; no other key; at most 16 capabilities, each known, none twice, a command target a canonical id other than its own. Anything else fails closed: the window rejects the manifest, the native installer refuses the package (`InvalidPackage`), and a copy already in the folder with such a declaration is listed as unusable and never loaded. The renderer and the native side read declarations, request needs and event needs with the same rules, tested against one file (`permissions.cases.json`).

**Grants, bound to a copy.** `inventory.json` keeps, per id, at most one grant: `{folder, version, sha256, capabilities, grantedAt}` -- the copy as listed, its version and its package hash -- written durably with the rest of the inventory, through its one writer. No secrets are kept. `extensions_set_grants(id, version, capabilities)` sets exactly the capabilities allowed: the native side chooses the copy (the one `list` reports) and refuses if it is not the `version` the user reviewed (`ExtensionChanged`: an update finished meanwhile), accepts only capabilities that copy's manifest requests (`NotRequested`), and removes the grant when the list is empty. A grant applies only while it binds the copy whose code runs:

- an **update** (or a reinstall, another copy, an installed copy over a development sample) has none of it -- the old grant is shown as the previous version's, never used; what the new version requests is reviewed again;
- a **rollback** to the previous copy finds its grant again (the same copy) unless the new copy was granted meanwhile;
- **uninstalling** removes the grant;
- **disabling** keeps it, but a disabled extension is not loaded and nothing privileged it asks is allowed; enabling it again restores what it had;
- a grant record that is not valid (a capability that is not one, an id that is not one) is dropped and said (a recovery); an inventory that cannot be read is restored from its last good copy (grants included) or, failing that, rebuilt with no grant (EXT-02 below). A grant is never applied to a capability the copy's declaration does not request.

**Native authorization.** Every request an extension makes is a message from the host process, which stamps it with the extension's real id, workspace and generation -- whatever the script put in it (the bootstrap overrides them, the host stamps them again). `extension_host.rs` checks each before the window sees it:

1. the stamped id must be an extension this host session loaded; what it is (`HostCopy`: folder, version, hash, declared capabilities) was read natively at its `load`, from the inventory's choice (`host_copy`) -- never from the window -- and recorded only when the host answered that it loaded it (a load that fails leaves what was there) (`NotLoaded`);
2. what the request needs (`need_of_request`): nothing, a capability, or a refusal (`NotOwned`, `InvalidRequest`, `UnknownMethod`);
3. `HostAuthority::allow`, for every request -- mandatory ones too: the folder is trusted now (Workspace Trust, native), the extension is enabled now, `HostCopy` is still the copy installed (`ExtensionChanged` after an update or uninstall); and for a capability, its declaration requests it and the inventory's grant binds that copy and allows it (`PermissionDenied`) -- read from the inventory in memory, every time;
4. allowed: passed to the window, which acts on it. Refused: the extension's request is answered here (`{"ok": false, "error": {"code", "message"}}`, naming the capability, never data; written by a thread of its own, so the reader of the host's output never blocks on its input), the window never sees it, and is told (`ext-host-denied`: extension, method, capability, code) when it is something the user can act on -- a capability, or a request that is not the extension's to make -- once per repeat, at most 1000 per host.

What the window sends is checked the same way: a `load` only for an enabled extension in a trusted folder, with a valid declaration (F5); an event only while the extension may act, and only if it may receive it now (`documents.*` needs `documents.read`); a call into an extension's code (`activate`, `command.run`, `view.items`, `provider.invoke`) only while it is enabled, current and trusted -- its `deactivate` always, so it can let go. The window's answer to an extension's request is checked again when it comes back (EXT-16, below): it is delivered only for a request this session passed on and is still waiting on, and only while what that request needed is still allowed. Nothing the window or the script claims -- an id, a capability list, a trust flag, a grant -- is read: only the stamped id and the native inventory and trust store.

**The window** applies the same rules to what reaches it (the browser preview and the tests run extensions in-process, with no native side) and to the events it sends; refusals of either side are kept in `HostSnapshot.denied` (the last per extension, until what it needed is allowed; a repeat is not published again) for the Extensions view. A view row may name only its own extension's commands: one naming another's is shown without it (a row would otherwise make the user run another extension's command for it).

**Consent and revocation.** Installing or updating a package that declares capabilities asks first (`ExtensionInstaller` `consent`, App's dialog): _Install without allowing_ (first: what Enter picks), _Install and allow_, or dismiss -- Escape, Cancel, or another dialog taking its place -- and nothing is installed. An update shows what the previous version was allowed and asks again. What was allowed is granted natively once the new copy is in place. An extension's page has a **Permissions** section: each requested capability in plain words, _Allowed_ or _Not allowed_, Allow / Revoke, Allow all / Revoke all, and what a previous version was allowed. It shows only what the native side confirmed (`Saving…` meanwhile; a refusal is `Not changed: …`). An extension whose request was refused shows **Permission Needed** with what it asked for -- beside **Active** when it is running (EXT-16), as its status when it is not.

- A grant or a revocation holds for the **next request**, in the running host: no restart. A request already passed to the window when the revocation completes may still be carried out by the window, but its answer is withheld (EXT-16, below); code already loaded stays loaded (revocation does not unload); its event subscriptions stay, but events are checked as they are sent, so they stop at once (and start at once when allowed).
- Registrations (commands, views, providers) are mandatory: no permission change leaves a handler that needs a capability callable without it, because handlers need none -- what a handler then asks is checked like any request. A restart, a reload or a new host generation starts from the inventory again: nothing of a session is carried over.

**Workspace Trust** stays a separate, mandatory gate: every load, call into an extension and request re-checks it natively, per copy (limited mode, above: only a manifest declaring `capabilities.untrustedWorkspaces` runs in an untrusted folder, and never for a secret, a program or a contained server); and when the open folder stops being trusted (`set_workspace_trust`, `forget_trusted_folder`), the native side ends every extension host itself. A capability never stands in for trust, nor trust for a capability.

**Migration.** A manifest without `permissions` (made before EXT-07) is _legacy_: with code it is taken to request what every extension could do before -- `documents.read`, `editor.control`, `workspace.fs.read`, not other extensions' commands (those must be declared) -- and is allowed none of it until the user allows it on its page; without code it requests nothing. Legacy packages are not reviewed at install (they declare nothing to review); their page says so. The repository's sample and catalog extensions now declare `documents.read` in new versions -- Hello World 2.0.1 (the sample) and 2.1.1, Word Count 1.0.1, TODO Highlighter 1.0.1 -- published beside the versions before them, which are unchanged (the same packages and SHA-256s).

**Threat model and limits.**

- The boundary is QuickJS confinement plus the native check -- and, since EXT-10, the OS sandbox around the host process.
- The window conveys the user's consent, as it does for Workspace Trust; a compromised window is outside this model (it performs the privileged operations itself). The native side guarantees that only what a copy declares can be granted, bound to that copy, and that nothing ungranted reaches the window.
- `commands.execute:<id>` lets the caller pass data to that extension, which acts with its own permissions -- a deliberate, named trust between two extensions, not a transitive grant.
- A development copy (a repository sample, mutable) is bound by folder and version, not by a package hash; what is checked is the declaration of the code loaded.
- Mandatory APIs carry some information by design: a language provider is asked with the document's URI, language and version (not its text) for the documents of its language, and decorations may carry hover text on any workspace file (Yavin's fixed styles only).
- A grant record that is not even of the right shape (not a list of strings) makes the whole inventory unreadable: it is restored from its last good copy, or rebuilt -- every extension disabled, no grant (EXT-02's recovery). Extensions cannot write the inventory.
- Not addressed here: package signatures (EXT-09, below). F3, F4, F6, F7 and a `load` that times out are EXT-08's (below).

### Permission revocation and runtime enforcement (EXT-16)

What a revocation guarantees, and when -- traced from `extensions_set_grants` (one inventory write under the service's lock) through `authorize` (the inventory in memory, under the same lock, for every request) to the host boundary.

- **Next request.** Every request, event and call into an extension is authorized when it reaches the native boundary, against the inventory as it is then. Nothing caches a grant: not the host session (`HostCopy` records what the code is, never what it may do), not the window (its own check reads the registry, which shows only what the native side confirmed), not a profile (profiles never grant, EXT-13).
- **Answers in flight.** A request the native side allowed and passed to the window is remembered with the capability it needed. When the window answers, that capability is authorized again. If it has been revoked since -- or the extension was disabled, updated, uninstalled, or the folder stopped being trusted -- the extension is answered with that refusal (`PermissionDenied`, `ExtensionDisabled`, `ExtensionChanged`, …) and nothing of what the window found; the withheld answer is recorded (EXT-14). An answer to a request the session is not waiting on (never asked, already answered, its extension unloaded) is refused (`NotPending`). The window applies the same rule to what it runs itself: a capability revoked while a method awaited is answered `PermissionDenied`. What the window already did for such a request (opening a location) is done; it is not undone.
- **Native operations.** A secret operation (EXT-13) is checked and carried out under the inventory's lock: a revocation, a disable or an update either comes first (the operation is refused) or waits until the operation is done (it completes). Once `set_grants` answers, no secret operation it revoked is still running.
- **Being told.** A refusal is told to the window once, not on every repeat -- unless a grant changed since it was told (`grants_revision`). Before EXT-16 a refusal after allow → revoke was taken for a repeat of the one before the grant, which the window had already forgotten, so a running extension blocked again showed nothing.
- **Scope.** A revocation changes only that extension's grant for that copy: its other capabilities, other extensions' grants, its copies and their signature records (EXT-09/EXT-15) are untouched. It is in the durable inventory, so it holds after a host restart, a crash, a reload and an application restart, and a profile switch does not bring it back. Disabling, updating (a new copy has no grant), rolling back (the old copy's own grant) and uninstalling are as EXT-07 describes; a closed window or a crashed host leaves no session to carry anything over (EXT-08, EXT-11).

**What the user sees.** An extension's page lists what it requests with _Allowed_ / _Not allowed_ and a summary ("1 of 2 allowed"). Revoke and Allow are buttons (keyboard-reachable). A change is confirmed only after the native side has made it ("Revoked: Read your open documents. Yavin refuses it from …'s next request.", `role="status"`), and a refusal says why ("Not changed: …", `role="alert"`). A capability whose request Yavin just refused is marked _Blocked_, with the request. A running extension's status is **Active**; a blocked permission (**Permission Needed**) and an update (**Update Available**) are separate notices beside it, on its card and its page. A stopped extension (Disabled), a failed one (Failed) and one with only an update available are never shown as security-blocked.

**Tests.** `extension_host.rs` (`ext16_*`): an answer to a request revoked or disabled meanwhile carries nothing; an answer to no waiting request is refused; revoking one capability leaves the others; a refusal after a revocation is told again. `extension_service_tests.rs` (`ext16_*`): a revocation waits for the secret operation already allowed and refuses the next one (a store that blocks mid-read); a revocation touches nothing else and survives a restart and profile switches. `extension_host_real_tests.rs`: through the real, sandboxed host, a running extension's in-flight request is revoked and the window's answer never reaches it; its next request never reaches the window. `extensions.test.ts`, `marketplace.test.ts`: the window's rule and the status precedence. UI tests (mock and the installed application): view, allow, revoke, confirmation, the blocked marker and notices. Without the fixes the reproduction tests fail: the document text reached the extension after the revocation, and `set_grants` answered while a secret read it should have covered was still running.

**Limits.** An action the window has already carried out for a request allowed before the revocation (an editor action, a file read whose result is then withheld) is not undone. Revocation does not unload code or end a host. The window conveys consent; a compromised window is outside this model (EXT-07).

### Extension host isolation and reliability (EXT-08)

**One host at a time, natively.** A host's identity is its native session: a number never reused, bound to its own process and pipes -- nothing a script or the window says can claim another. Starting a host **retires** every other of its window (every other, before EXT-11 made hosts a window's: [EXT-11](#multi-window-and-session-isolation-ext-11)): marked first (from then on nothing it sends is passed on, and nothing can be sent to it: `HostRetired`), then ended -- whether or not the window stopped it. Every message is checked against its session:

- the first `init` the window sends is the session's identity (workspace, generation); any other message the window sends with another stamp is refused (`StaleGeneration`), and any message the host sends with another is dropped;
- what only an extension's code says -- a `response`, a `log`, a `request` -- passes only for an extension this session loaded (a `loaded` only for a load it was sent, an `unloaded` only for an unload it was sent); a call into an extension's code, or an answer to one, is refused at once (`NotLoaded`) for an extension the session does not hold, not left to the host;
- EXT-07's checks are unchanged and come after these.

The window's own registries that outlive a host -- language providers and decorations -- record the host generation that added each entry; a host's cleanup (its end, a crash, a deactivation) removes only its own, never its replacement's, and a provider id (which restarts per host) is unregistered only by its own host. Shutdown, retirement and reconciliation are idempotent.

**Timeouts and cancellation.** The host handles messages in order, so an `unload` is handled after any load or call still running. When a load or an activation fails -- a timeout included, after a load the host may yet finish -- the extension is marked failed first (nothing it asks is served from then on), its contributions are removed, its code is unloaded, and the failure is reported only once the host has answered the unload (`release`). A host that does not answer an unload in time is ended, not used again; the next use starts a new one. Deactivation does the same. A failed extension stays failed in its host until Restart or Reload (EXT-05); a retry starts clean. Calls into an extension (commands, providers, views) are not cancellable inside it: a timed-out call's late answer is dropped (its request is no longer pending), and what it then asks is checked like any request.

**Bounded output.** A process's stderr is read in chunks into one line at a time, at most 16 KiB (`pump_lines`, all of Yavin's server processes): a longer line is cut and marked and the rest of it read and dropped -- also a stream with no newline at all -- and the pipe is drained to its end, so the child never blocks on it. Invalid UTF-8 is replaced. For an extension host, at most 200 lines (each 1000 characters) are passed on, then one notice; the latest 20 lines are always kept and, when it wrote more, passed on at its end (what it said before a crash). Its output is text for its output channel only -- never a trust or authorization decision (EXT-06 F2), never an error code.

**Redirects and request segments.** A relative `Location` is resolved against the URL of the hop that sent it -- root-, path- and parent-relative, as a browser would (`url::Url::join`) -- never against the registry's origin, and the result is checked again as every URL is (EXT-06: one origin, HTTPS, no query, no dot segment, the approved CDN only for open-vsx.org), at every hop, within the same redirect limit. What a URL parser would read otherwise than written is refused in a relative `Location` before it is resolved: a backslash, an encoded dot or separator (`%2e`, `%2f`, `%5c`), a malformed escape, whitespace or control characters. An absolute `Location` is checked exactly as written. An Open VSX request segment (namespace, name, version) is refused, never encoded into something else, if it is empty, `.` or `..`, longer than 128 bytes, or holds `/`, `\\`, `%`, `?`, `#`, whitespace or control characters; what is left -- Unicode and reserved characters valid in a segment -- is percent-encoded by a URL builder (`api_url`).

**Declarative contributions follow the copy.** Every theme and snippet carries the copy that contributes it (`copy`: its folder and version -- an update, a reinstall or a rollback is another copy in a folder of its own). The store reads again whatever belongs to a copy it has not read, so an update with the same paths applies its new content; files of other copies are not read again, and a copy that is gone is forgotten. A theme's id does not change with its copy, so the user's choice keeps naming it; the editor re-applies a redefined theme that is in use, and falls back to Yavin Dark when the selected one disappears. Reconciling again with nothing changed reads and changes nothing. A development copy (mutable, one folder) is read again only when its version changes.

### Extension OS sandbox and resource governance (EXT-10)

`crates/ide-workspace/src/sandbox.rs` (the sandbox), `lsp_process.rs` (`ServerProcess::spawn_sandboxed`: the same framing, threads and exit report as every server), `src/extension_host.rs` (`HostResources`, the native bounds), `crates/ide-plugin-host/src/watchdog.rs`, `src/services/extensions/hostResources.ts` (the settings).

**What it adds.** EXT-07 decides what the bridge allows, EXT-08 which session speaks, EXT-09 which package is installed. None of them contained the host process itself: before EXT-10, extension code was confined by QuickJS alone, and code that escaped QuickJS would have run with the user's rights -- every file, the network, any process. EXT-10 puts the process in an operating-system sandbox, set up before it runs, so the confinement no longer rests on one layer.

**Why this is possible without breaking anything.** The host needs nothing from the system: Yavin reads each extension's code natively and sends it on stdin (`load`, EXT-02); everything an extension asks is a message on stdout that the native layer decides (EXT-07). So the sandbox grants it nothing but its three pipes -- and every existing extension, API and test runs unchanged in it (the real-host tests run the real host in the sandbox).

**Windows** (the platform Yavin ships and CI runs on), `sandbox::spawn`:

| Mechanism                                                                                               | What it enforces                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| ------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| AppContainer `Yavin.ExtensionHost`, **no capabilities** (`PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`) | Its token carries the container's SID: it opens only objects that grant that SID or "ALL APPLICATION PACKAGES". The user's files, Yavin's data (`%APPDATA%`, the inventory, extension storage, other extensions' folders), the repository, credentials: refused. Network: no `internetClient`/`privateNetworkClient` capability, so Windows Filtering Platform refuses its connections, loopback included. Other processes (Yavin's included) cannot be opened. Its named objects are in a namespace of its own. |
| Its program granted read and execute (an ACE for the container's SID on that one file)                  | A development or extracted build (a folder the user owns) can be run from the sandbox; an installation in Program Files already grants all application packages that. Nothing else is granted.                                                                                                                                                                                                                                                                                                                   |
| Its own Job Object                                                                                      | `ActiveProcessLimit` 1 (it can start no process), `JobMemoryLimit` (committed memory of the process), a CPU **hard cap**, all UI restrictions (desktop, clipboard, global atoms, other windows' handles, system parameters), `KILL_ON_JOB_CLOSE` (it ends when Yavin's handle closes, however Yavin ends), `DIE_ON_UNHANDLED_EXCEPTION`.                                                                                                                                                                         |
| `PROCESS_CREATION_CHILD_PROCESS_RESTRICTED`                                                             | No child process, independently of the job. (It is also why the host is started `DETACHED_PROCESS`: a console would need a `conhost.exe` started on its behalf, which the policy refuses.)                                                                                                                                                                                                                                                                                                                       |
| Mitigations                                                                                             | No Win32k system calls, no dynamic code, strict handle checks, no legacy extension points, no remote or low-integrity images, no non-system fonts.                                                                                                                                                                                                                                                                                                                                                               |
| `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`                                                                     | It inherits exactly its three pipe ends, made inheritable only for the creating call; none of Yavin's other handles.                                                                                                                                                                                                                                                                                                                                                                                             |
| Environment                                                                                             | `SystemRoot` and `LOCALAPPDATA` only -- Windows needs the latter to create an AppContainer process (error 203 without it) and replaces it, adding `TEMP`/`TMP`, with the container's own folder. No token, path or user folder of Yavin's environment reaches it.                                                                                                                                                                                                                                                |
| Created suspended                                                                                       | In its job, with all of the above, before its first instruction; resumed only then.                                                                                                                                                                                                                                                                                                                                                                                                                              |

The working folder is the Windows folder; the process runs at below-normal priority. Every step that fails fails the start with `SandboxUnavailable` and a reason (`… cannot be run from its sandbox: it is not readable there`, `its job's limits could not be set`, …). **There is no unsandboxed fallback** -- the host does not start, the window says so ("Host Unavailable": _Extension code runs only in Yavin's sandbox, which is not available: …_), and declarative extensions (themes, snippets) are unaffected.

**Other platforms.** Not implemented: `sandbox::spawn` refuses (`SandboxUnavailable`), so **no extension code runs** off Windows. Linux namespaces/seccomp/Landlock and the macOS sandbox were not implemented because they could not be tested here; claiming them would be claiming what is not proven.

**Threat matrix** -- extension code that escaped QuickJS (the worst case), running in the host:

| It tries to                                                                                       | Result                                                                               | Enforced by                                                              |
| ------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------ | ------------------------------------------------------------------------ |
| read or write the user's files, the repository, Yavin's data, other extensions' data, credentials | refused (access denied)                                                              | AppContainer                                                             |
| list the user's folders                                                                           | refused                                                                              | AppContainer                                                             |
| read its own program, the operating system's files                                                | allowed (read only)                                                                  | what all application packages may read                                   |
| connect to the network, loopback included                                                         | refused (Windows drops it: the connection times out)                                 | AppContainer, no network capability                                      |
| start a process (cmd, itself, anything)                                                           | refused                                                                              | job (1 process) and the child-process policy                             |
| open Yavin's process or another                                                                   | refused                                                                              | AppContainer                                                             |
| use a handle Yavin holds                                                                          | nothing inherited; a guessed value is invalid (strict handle checks end the process) | handle list, mitigations                                                 |
| read Yavin's environment (tokens, paths)                                                          | only `SystemRoot` and its own folders                                                | explicit environment                                                     |
| allocate past the process limit                                                                   | refused (the allocation fails; the host carries on)                                  | job memory limit (hard)                                                  |
| use more CPU than its cap                                                                         | throttled                                                                            | job CPU hard cap                                                         |
| use the clipboard, desktop, windows, global atoms                                                 | refused                                                                              | job UI restrictions, no Win32k                                           |
| outlive Yavin                                                                                     | ended with Yavin                                                                     | `KILL_ON_JOB_CLOSE`                                                      |
| send through the bridge what it may not                                                           | refused natively                                                                     | EXT-07 (unchanged)                                                       |
| speak for a retired or other session                                                              | dropped                                                                              | EXT-08 (unchanged)                                                       |
| flood the window                                                                                  | bounded: `MAX_PENDING` waiting requests, a message budget                            | this layer                                                               |
| crash in a loop                                                                                   | not started again for a minute after 5 crashes                                       | this layer                                                               |
| **write in its own container folder** (`…\Packages\yavin.extensionhost\AC`)                       | **possible**                                                                         | -- (private to the container, shared by its sessions; no API reaches it) |
| **read files any application package may** (OS files, Program Files)                              | **possible**                                                                         | --                                                                       |
| **exploit a Windows kernel or AppContainer bug**                                                  | **possible**                                                                         | outside Yavin's control                                                  |

**Resources** (`HostResources`: the user's settings, sent by the window when it starts a host, each value bounded natively; the window's `init` may ask for less, never more):

| Limit                                                                    | Default                              | Bounds                    | Enforcement                                                                                                                                    |
| ------------------------------------------------------------------------ | ------------------------------------ | ------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| Host process memory, `extensions.host.memoryLimitMb`                     | 1024 MiB                             | 256–4096                  | **hard, OS** (job committed memory)                                                                                                            |
| CPU, `extensions.host.cpuCores`                                          | 1 processor                          | 1–64                      | **hard, OS** (job CPU rate hard cap)                                                                                                           |
| Processes                                                                | 1                                    | fixed                     | **hard, OS** (job, child-process policy)                                                                                                       |
| Memory per extension, `extensions.host.extensionMemoryLimitMb`           | 64 MiB                               | 16–512, ≤ half the host's | **runtime** (QuickJS memory limit)                                                                                                             |
| One call into an extension, `extensions.host.callTimeoutMs`              | 2000 ms                              | 100–30000                 | **runtime** (QuickJS interrupt)                                                                                                                |
| Loading an extension, `extensions.host.loadTimeoutMs`                    | 5000 ms                              | 500–60000                 | **runtime** (QuickJS interrupt)                                                                                                                |
| An entry QuickJS cannot interrupt                                        | 2 × its limit + 1 s                  | fixed                     | **hard, process**: the watchdog ends the host (exit 70), seen as a crash                                                                       |
| Message size                                                             | 1 MiB                                | fixed                     | native and host (IDE-08)                                                                                                                       |
| Messages per host                                                        | burst 5000, then 2000/s              | fixed                     | native: dropped, a request answered `RateLimited`, the window told once per burst                                                              |
| Requests waiting for the window                                          | 256 per host                         | fixed                     | native: `TooManyRequests` at once                                                                                                              |
| stderr                                                                   | 200 lines × 1000 chars, last 20 kept | fixed                     | native (EXT-08)                                                                                                                                |
| Crashes                                                                  | 5 within 60 s                        | fixed                     | native, per window (EXT-11): `HostCrashedRepeatedly`, no start until the oldest is a minute old (the window holds at 3, until Restart: EXT-05) |
| Waits per kind (command 30 s, view 5 s, provider 1.5 s, activation 10 s) |                                      |                           | **best effort**: the window stops waiting; the host's own deadline is what stops the code                                                      |

The settings are user scope only: a project's workspace settings cannot give extensions more.

**Lifecycle.** Starting a host is one step under a lock: retire its window's others (EXT-11), start it, record it (EXT-08's "one host at a time" held even for concurrent starts -- without the lock, two starts at once could each find no other running and both run). A host that ends on its own (killed, crashed, ended by its watchdog or its job) counts as a crash; one Yavin stopped or replaced does not. At its end, whatever it had waiting is let go (no pending request outlives it), and late messages of a retired session are dropped (EXT-08). EXT-09's trust decisions and the install path are untouched: the sandbox concerns running code, not installing it.

**Failure behavior.** `SandboxUnavailable` (the sandbox could not be set up, or this platform has none), `HostCrashedRepeatedly` (the backstop), `HostFailed` (anything else about starting the process) -- each `Code: message`, typed by the window (`ExtensionError`), never with more detail than the program's path and a Windows error number.

**Tests** -- real enforcement, not mocks: `crates/ide-workspace/tests/sandbox.rs` starts the test binary itself in the sandbox, exactly as the host is started, as a probe that tries everything above and reports what Windows did: it is in an AppContainer; its environment is the four variables, the three pointing into its own container; it cannot read, write or list a file in the user's temporary folder or beside the repository; it can read its program and `kernel32.dll`; it cannot start `cmd.exe` or itself; it cannot reach a listener on loopback (the test checks nothing connected); it cannot open its parent; 32 MiB allocates, 512 MiB past a 256 MiB job does not; each mitigation reads back on; a handle value of the parent's is nothing to it (strict handle checks end it). Also: the job's limits as Windows reports them, kill and drop end it, and a missing program or invalid policy starts nothing. `extension_host_real_tests.rs`: the real host's token is an AppContainer's and it is in a job, and the sample runs there; three extensions within their own heaps cannot together pass the host's 256 MiB (the third 100 MiB is refused, the host answers on); five crashes refuse the sixth start, while stopped hosts do not count; eight concurrent starts leave exactly one host that speaks. Unit tests: `HostResources` bounds and refusing an unknown field (`sandbox: false`), the `init` limits always bounded, `MAX_PENDING`, the message budget, a sandbox that cannot be set up starting nothing (and the policy it was asked for), the watchdog. `hostResources.test.ts` and `extensions.test.ts`: the settings are user-scoped and bounded; `SandboxUnavailable` reaches the window typed and explained. **Removing enforcement fails them**: each of twelve mutations (no AppContainer, every inheritable handle inherited, no job memory limit, child processes allowed, Yavin's environment inherited, no mitigations, the window's `init` limits trusted, no bound on waiting requests, starts not serialized, no crash backstop, no message budget, a watchdog that never fires) makes at least one test fail.

**Limits.** No sandbox off Windows (extension code does not run there). The CPU cap is configured and read back from the job, not measured under load. The watchdog is proven by its own tests, not by code QuickJS cannot interrupt (none is known to the tests). The container's private folder is writable and shared by its sessions. AppContainer is not a security boundary against kernel or AppContainer vulnerabilities. Network isolation is tested on loopback; for other addresses it rests on the same Windows mechanism (no network capability), not on a test.

**Workspace read-ACL primitive (EXT-33 Q5, foundation only).** `sandbox::{grant_read_tree, revoke_read_tree, container_aces}` add/remove a single inheritable **read-only** (`FILE_GENERIC_READ`) ACE for a per-name container SID on a folder, merged into its DACL (other ACEs preserved), and count a SID's ACEs for verification. This is the mechanism a future contained C2 server would need to read a workspace. It is native-only, used by no production code, and **C2 is not enabled**: `tests/workspace_acl.rs` proves live that a sandboxed process with only this ACE can read but cannot create/modify/delete, that a pre-existing `ALL APPLICATION PACKAGES` write ACE defeats it (so a safe grant must refuse such trees), and that revocation leaves zero residue. The **safe grant** (`workspace_acl.rs`: `safe_grant`/`revoke`/`reconcile`) is now implemented and verified: it refuses an outward-reparse tree and a tree a pre-existing broad write ACE already makes container-writable (`sandbox::container_writable`), grants and verifies effective read-only, journals before mutating, and reconciles residue a crash left (zero-ACE verified); a corrupt journal fails closed. Reads cannot escape the root through a junction (the target's DACL governs; proven), and a workspace hard-linked to outside data is refused (`external_hard_link`; hard links are same-volume so enumeration is complete). `WorkspaceGrantManager` runs grant/revoke off-thread with explicit states (Pending/Granted/Revoking/Failed/RecoveryRequired), readies a server only after verification, serializes ACL work, and cancels with rollback. Measured: 100k-file grant ≈ 2.6 s, 500k ≈ 26 s → async + cancellable is required. **Still to build before C2:** the per-workspace SID derivation and consent/host wiring; plus human approvals. E5 stays blocked (`PROCESS_CAPABILITY_DESIGN.md` §24).

**The C1 filter broker (EXT-33 E1).** `crates/ide-workspace/src/broker.rs` reuses this same `sandbox::spawn` to run a one-shot stdin→stdout filter named by a Yavin-authored, typed profile: the program's identity is pinned by SHA-256 and verified at every launch from a handle held with no write/delete sharing (no swap between check and launch); arguments come only from typed slots (enum, bounded int, bare file name), never raw; stdin (≤ 8 MiB), stdout (≤ 16 MiB), a total deadline, one process, 512 MiB and host-wide concurrency are bounded; and if the sandbox cannot be set up the run fails rather than running unsandboxed. It is **private to the native side** -- no Tauri command, no window binding -- and E1 registers no profiles and exposes nothing to extensions; consent and the extension API are later phases. `tests/broker.rs` drives a probe through the broker and confirms, from inside, that a C1 filter is an AppContainer denied files, loopback, child processes and its parent, plus identity, bound, timeout and cancellation behaviour. EXT-33 E3 measured every limit live through the broker — the 512 MiB job memory cap (a 600 MiB allocation refused), the CPU hard cap under a 20-core spin (~8% of the uncapped budget), the stderr bound (an 8 MiB flood kept to 64 KiB with the pipe still drained, so no deadlock), and slot release on every termination path (crash, deadline, cancel, revoke, refusal) — and fixed a stderr-clamp that was dead code because the read buffer divided the cap evenly. See `PROCESS_CAPABILITY_DESIGN.md` §20, §22.

**Consent and grants (EXT-33 E2).** `crates/ide-workspace/src/grants.rs` is the native grant authority that gates the broker: a C1 filter runs only when the user has granted it (**deny by default**). A grant binds the extension id and installed copy (version + package hash), the program's canonical path and SHA-256, the profile, the scope (C1) and optionally a workspace, with an id for revocation; any change to those is a new grant (reapproval). Consent is created only by an `Approver` — a native OS dialog in production — never by anything the renderer or an extension says, so a window cannot forge approval or an extension approve itself. `run_c1` authorises, then runs through the broker with a `LaunchObserver` so `revoke` can **end a running process before it returns**; the authority's lock is held across register-at-launch and revoke, so a launch-versus-revoke race ends the process either way. Grants are Yavin's own: atomic JSON in the app config folder, separate from the trust store, fail-closed (an unreadable, corrupt or unwritable store grants nothing). `tests/grants.rs` proves the path end to end, including revocation ending a running filter. See §21.

**The extension API (EXT-33 E4).** `src/process_capability.rs` (`ProcessCapability`) is the one native bridge from an extension's `yavin.process.runFilter(profileId, slots, input)` to the grant authority and broker. The request (handled like `secrets.*`: capability-gated, answered natively, the window never holding the process) names only a profile id and typed slots — never a program or raw arguments. Two native gates apply: the `process` capability (EXT-07 `allow`), then the specific grant (`GrantAuthority`). Identity is the loaded `HostCopy` (extension id, version + package hash), never the request; the program is the profile's. A per-extension concurrency cap of two is enforced in the grant authority. Consent is a native dialog (`process_request_consent`/`process_revoke`/`process_grants` commands let the window trigger and manage it, but the decision and identity are native). Yavin ships **no profiles** in E4, so every call is `UnknownProfile`; the renderer _Allow_ affordance and a per-call cancel token wait for the first reviewed profile. A real-host test drives a QuickJS extension through the whole path. See `PROCESS_CAPABILITY_DESIGN.md` §23.

### Extension diagnostics, logs and recovery (EXT-14)

`src/extension_diagnostics.rs` (the model, the catalog, redaction, the bounded log), `extension_service.rs` (install, rollback, recovery and profile records; `diagnostics_for`, `clear_diagnostics`, safe mode; the commands), `extension_host.rs` (host, bridge and secret records, through `HostAuthority::note`), `marketplace.rs` (`stage` records its failures), `diagnostics.ts` and `ExtensionDiagnostics.tsx` (the window's side).

**Before EXT-14.** Every failure reached the window as a `Code: message` error and was shown once -- an operation's failure, a status, a refusal on a permission page -- then gone. The inventory's recovery notes (EXT-02) were never shown. An unknown code became "something went wrong". A crash's reason could include the host's last line of stderr (an extension's own output). Nothing was kept, correlated or copyable.

**The model** (`Diagnostic`): a stable `code` (the native error code), its `category` and `severity`, `refusal` (Yavin said no on purpose -- a check held) or not (something broke), the `extension` and its `version`, the `window` and `session` of a host's records (EXT-11), the `phase` (install, update, load, activation, request, event, host, secret, profile, recovery), a user-safe `summary`, a `remedy` where there is one, a redacted `detail`, a `correlation` (`install-<op>`, `session-<n>`, `profile-<id>` -- a grouping, never an authorization), a `count`, and its `source` (`native`, or `window` for the few things only the window observes). **One catalog** (`classify`) gives every code its meaning; the window classifies nothing.

| Category                  | Example codes                                                                                         | Refusal or failure                                 |
| ------------------------- | ----------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| Installation              | `IntegrityFailed`, `UnsafePackage`, `ManifestMismatch`, `InstallRolledBack`, `MarketplaceUnavailable` | refusal (the package); failure (rollback, network) |
| Package trust             | `SignatureMissing`, `SignatureInvalid`, `UntrustedKey`, `KeyRevoked`, `VerificationUnavailable`       | refusal                                            |
| Permission                | `PermissionDenied`, `NotOwned`, `UnknownMethod`, `TrustRequired`, `ExtensionDisabled`                 | refusal                                            |
| Dependencies / API        | `DependencyMissing`, `DependencyNotLoaded`, `WouldBreakDependents`, `IncompatibleApi`                 | refusal                                            |
| Sandbox                   | `SandboxUnavailable`                                                                                  | refusal                                            |
| Crash / timeout           | `HostCrashed`, `HostCrashedRepeatedly`, `HostWatchdog`, `ActivationTimeout`                           | failure                                            |
| Resource                  | `TooManyRequests`, `MessageBudget`                                                                    | refusal                                            |
| Secret storage            | `SecretStorageUnavailable`, `SecretOwnerChanged`, `SecretCorrupted`                                   | failure / refusal                                  |
| Profile / recovery / host | `ProfileDependency`, `InventoryRecovered`, `SafeMode`, `HostFailed`                                   | as listed in the catalog                           |

**Where records are made** -- natively, where the failure happens: an install or update that fails (`stage`, whatever the caller), a rollback, the inventory's recovery notes (shown as `InventoryRecovered`), a host that cannot start (sandbox, crash loop, anything else), a host that ends on its own (`HostCrashed`; `HostWatchdog` for the watchdog's exit code), every bridge refusal (with the method name only), a load, event or call refused natively (dependencies, API, disabled, trust, safe mode), a flood past the message budget (once per burst), a secret request refused or failed (never its value), a profile switch that leaves extensions unable to load. The window reports only an activation that failed or timed out (`ActivationFailed`, `ActivationTimeout`) -- by code, never with the extension's message -- and the native side accepts only those codes, for a valid extension id, classifies them itself and marks them as the window's.

**Redaction** (`redact`), applied to every detail before it is kept: absolute paths (`C:\…`, `C:/…`, `\\server\…`, `/home/…`, `~/…`, `file:…`) become `<path>`; `token=`/`password:`/`…_key=`-style values and environment assignments (`GITHUB_TOKEN=…`) keep their name only; the word after `Bearer`/`Basic` and long hex or base64 runs become `<redacted>`; a URL keeps only its origin (no user, path or query); control characters go; at most 500 characters. What is never given to a record at all: secret values (the native secret path passes only the code and the method), extension output (stderr, error messages of extension code), request or response payloads, file contents, environment variables, the workspace's root. **A helper's test is not the proof**: the tests read the actual records, reports and files after real failures (a failing credential store, refused requests, a damaged inventory) and look for the values.

**Bounds and retention.** In memory, the latest 500 records; a record repeated within 10 s (same code, extension, window and session) increments the earlier one's `count` instead of being added -- a flood stays one line. On disk, `<extensions>/.diagnostics/diagnostics.jsonl`, rotated to `diagnostics.1.jsonl` at 256 KiB: never more than two files, about 512 KiB; read back (bounded) at the next start. Writing is best effort: a full disk, a locked file or a file where the folder should be drops the write -- recording still works in memory, and no enforcement decision, cleanup or recovery waits on it. Clearing is the user's: the window's records and the application's, in memory and on disk, and the inventory's recovery notes -- nothing installed, enabled, granted, trusted or secret. Nothing is sent anywhere: there is no telemetry.

**Whose.** A host's records carry its window; a window sees its own and the application's (installs, recovery, profiles, safe mode), never another window's -- natively (`diagnostics_for(window)`, the window from Tauri). Clearing in one window leaves another's.

**The window's side.** Extensions view › ⋯ › _Show Extension Diagnostics_: each record says _Refused_ or _Failed_, its category, its code, the extension and version, how often, when; its summary, _Next:_ what to do, and its redacted detail on demand. _Copy report_ copies the native side's report as it is (the same redacted fields; the window adds nothing). _Clear_. A failure (crash, timeout, resource) of an enabled extension offers _Disable_ -- through the registry, the one source of an extension's state; a refusal offers nothing: there is no button that skips a signature, a permission, a dependency or the sandbox.

**Recovery and safe mode.**

- A failed install or update is a record (with what failed and why); a rollback is one (`InstallRolledBack`, with its install's correlation); a repaired inventory is one (`InventoryRecovered`, its note redacted). Recovery itself is unchanged (EXT-02): the last good copy is kept, a rebuilt copy has no signature record (EXT-09), grants stay with their copy (EXT-07), secrets with their owner (EXT-13) -- the tests check that clearing and safe mode touch none of them.
- Crash loops are held off natively (EXT-10's backstop, per window: EXT-11) and said (`HostCrashedRepeatedly`); nothing restarts endlessly.
- **Safe mode**: no extension code loads (`host_copy` refuses `SafeMode` first, for every extension), until it is turned off or Yavin restarts. It only refuses: what is enabled, installed, granted or signed is untouched, and turning it off restores exactly what was allowed. Declarative contributions (themes, snippets) still apply. It is in-memory, not persisted, so a restart never leaves the user in it unknowingly.
- Nothing is deleted to make recovery succeed; destructive cleanup (uninstall, deleting a profile and its secrets) stays the user's explicit action.

**Tests.** `extension_diagnostics_tests.rs`: every code the native system produces has a meaning (none falls through), refusals and failures told apart; redaction of paths (Windows, UNC, POSIX, `file:`), credentials (`token=`, `Authorization: Bearer`, `password:`, environment assignments, hex and base64 keys, API keys), URLs; length and control characters; a flood counted on one record; at most 500 records; at most two files of bounded size, read back bounded; a window seeing its own and the application's only, clearing its own only; the window's reports restricted, classified and redacted natively; the report redacted and window-scoped; a diagnostics folder that cannot be written changing nothing else. `extension_host_real_tests.rs` (the real, sandboxed host): bridge refusals recorded with window, session, extension and version, invisible to another window; a crash recorded for its window as a failure, with its session's correlation; the copied report holding no workspace path or payload; a failing credential store recorded with no trace of the secret in records, report or files. `extension_host.rs`: a sandbox that cannot be set up, a crash loop and a flood each recorded (the flood once). `extension_service_tests.rs`: install refusals (API, dependency), a rollback with its correlation, a repaired inventory with its path redacted, records surviving a restart, clearing that leaves installs, grants and the enabled set alone; safe mode refusing every load and changing nothing else. `openvsx_tests.rs`: each signature and integrity refusal of a real install path recorded as a trust/installation refusal, with no machine path. `extensions.test.ts`: an activation failure reported by code only. The UI test: refused and failed told apart, remedies shown, no action offered on a refusal, disable through the registry, the native report copied as it is, safe mode asked natively with a reload, clear.

**Limitations.** Diagnostics record what reaches the native layer; failures entirely inside the window (a provider that throws) stay in the extension's output channel. Redaction is pattern-based: a secret that looks like an ordinary word in a message an extension does not control could pass -- which is why extension output and payloads are never given to a record. Records are per Yavin installation and kept beside its extensions; two Yavin processes share the file (each appends; the in-memory view is each process's own). Safe mode is per run, not persisted.

### Extension profiles, settings and secrets (EXT-13)

`src/extension_profiles.rs` (profiles), `src/extension_secrets.rs` (the secret store), `extension_service.rs` (both, through the inventory: `select_profile`, `secret`, …), `extension_host.rs` (secret requests answered natively), `extension_permissions.rs` / `permissions.ts` (the `secrets` capability), `bootstrap.js` (`context.secrets`), `profiles.ts` and `ExtensionProfiles.tsx` (the window's side).

**Before EXT-13.** Settings lived in the window's settings registry (user and workspace scopes, in `localStorage`); `globalState` and `workspaceState` in `localStorage` too, keyed by the extension id the host stamps; the enabled set and grants in the native inventory. There were no profiles and no place for a secret -- an extension that needed a token could only put it in `globalState`, in plain text in the WebView's storage.

**Profiles** are named sets of which extensions are enabled and which values their settings take. **One is active for the whole application** -- like the workspace, Workspace Trust and the inventory; there is no per-window or per-workspace profile, which would be a claim nothing else supports.

- They live in the inventory (`profiles`), written with it in one durable write (EXT-02): a switch, a rename or a change of a value is all-or-nothing, survives a restart, and comes back with the last-good copy. The active profile's enabled set **is** the inventory's `disabled` -- what every load and every request checks (EXT-07, EXT-12) -- and the others are kept until selected. Two records cannot disagree because there is one.
- **Operations:** create (it starts as the active one is), select, rename, delete (never the default, never the active one), and set or remove one of an extension's setting values in the active profile. Ids are `[a-z0-9-]`, at most 32, made from the name; names one line of at most 64 characters; at most 20 profiles, 500 values, 4 KiB a value; a value must be the extension's own (`<id>.<key>`).
- **Missing or corrupt:** read, a profile record is made valid and said (a recovery note): the default profile always exists; an unknown active profile falls back to the default; invalid profiles, ids and values are dropped. An inventory from before EXT-13 has the default profile, with what was disabled. A record that is not profiles at all uses the default.
- **What a profile cannot do:** grant anything (grants stay per copy, given by the user: EXT-07) or skip a check. Enabling an extension by switching makes it eligible, nothing more: its signature (EXT-09), API and dependencies (EXT-12) are checked when it loads.
- **Dependencies:** a profile may disable an extension another enabled one requires. The switch is made, and says which extensions it leaves unable to load and why; they fail safe natively (`DependencyUnavailable`, EXT-12) until a profile enables what they need.
- **The switch, in a running window:** natively it holds at once (every request of a now-disabled extension is refused); the window then reloads extensions, so registrations of what is now disabled go and what is now enabled loads -- through the same lifecycle as any reload (EXT-08), one host per window (EXT-11).
- **Concurrency:** every change takes the inventory lock: concurrent switches serialize, each whole (a test switches from eight threads and checks the enabled sets are each profile's own).

**Settings scopes and precedence** for an extension's own (contributed) settings, as it reads them: **a value set for this workspace › the active profile's › the user's › the default.** A profile value the setting's definition does not accept is not used. An extension still reads only its own settings (IDE-07). Nothing is migrated between scopes: a profile starts with the values of the profile it was made from, and the user and workspace values stay where they are.

**State scopes.**

| State                                       | Scope                                                 | Store                                       |
| ------------------------------------------- | ----------------------------------------------------- | ------------------------------------------- |
| Profiles (enabled set, setting values)      | application                                           | native inventory                            |
| Grants (EXT-07), signature records (EXT-09) | installation, per copy                                | native inventory                            |
| Setting values: user / workspace            | user; workspace                                       | window's settings registry (`localStorage`) |
| `globalState` / `workspaceState`            | per extension; per extension and workspace            | `localStorage` -- **not secret**            |
| Secrets                                     | per extension, profile, and installation or workspace | **OS credential store**, native only        |
| Host session, pending requests              | window                                                | native (EXT-11)                             |

**Secrets.** `context.secrets.get(key, {scope})`, `.store(key, value, {scope})`, `.delete(key, {scope})`; `scope` is `"installation"` (default) or `"workspace"` (the workspace its host was started in). An extension needs the **`secrets`** capability -- declared in its manifest and granted by the user (EXT-07); without it, or disabled, or replaced, or with a dependency gone, it is refused like any request.

- **Native only.** A `secrets.*` request is decided like any other (the stamped id, the loaded copy, the grant: EXT-07, EXT-11), then **done in the native layer and answered to the host directly** -- never passed to the window, never counted as waiting for it. The window is told of a refusal (the method and the capability), never of a value. Values are not written to logs, the inventory, errors or diagnostics; errors name the key, never the value.
- **Backend.** **Windows: Credential Manager** (generic credentials, persisted for this user on this machine; Windows encrypts them with DPAPI under the user's logon). That protects them at rest and from other users of the machine. It does **not** protect them from other programs running as the same user -- they can read the user's credentials -- and it is not hardware-backed unless Windows is so configured; the sandboxed host itself (EXT-10) cannot reach the store, only Yavin can. **Elsewhere: none** -- every secret operation fails (`SecretStorageUnavailable`); there is **no plaintext fallback**. A store that is locked or failing fails the same way.
- **Naming and ownership.** A secret is `Yavin.ExtensionSecrets/<installation>/<profile>/<installation | workspace-<hash>>/<extension>/<key>` -- `<installation>` a hash of Yavin's extensions folder (two Yavins never share), the workspace a hash of its root (its case ignored). Keys are 1–128 letters, digits, `.`, `_`, `-`, starting with a letter or digit; values at most 1024 bytes. The stored value carries its **owner**: the extension's id and its copy's install origin (`registry <url>`, `openvsx <url>`, `file`, `development`, `unknown`). A read by a copy of another origin -- an unrelated package installed under the same id, a copy rebuilt by recovery (`unknown`) -- is refused (`SecretOwnerChanged`): it may overwrite or delete the secret, never read it. A value that is not Yavin's format, or names another owner, is `SecretCorrupted` / `SecretOwnerChanged`, never handed out.
- **Lifecycle.** An update or a rollback through the same source keeps its secrets (same id, same origin). Revoking `secrets` refuses reads and writes at once; allowing it again finds them. Disabling holds the same. **Uninstalling deletes all of its secrets**, every profile and scope (if the store cannot, a recovery note says so -- a reinstall from another origin still cannot read them). **Deleting a profile deletes its secrets first**; if they cannot be deleted, the profile is kept. Switching profiles shows the other profile's secrets. Recovery never makes a copy the owner of another's.

**Failure behavior.** `ProfileNotFound`, `ProfileActive`, `InvalidRequest` (a name, a value, a limit); `SecretInvalid`, `SecretTooLarge`, `SecretStorageUnavailable`, `SecretCorrupted`, `SecretOwnerChanged`, `NoWorkspace`, and EXT-07's `PermissionDenied` and `ExtensionDisabled` -- each `Code: message`, typed by the window, without a value.

**Tests.** `extension_secrets_tests.rs`: an extension reads back what it stored and nothing of another's; profiles and workspaces keep their own (a workspace's root case ignored), deleting a profile forgets its secrets only; another origin or a rebuilt copy cannot read but may replace; an uninstall forgets every secret of the extension, no other's, and another installation's are untouched; names, values, owners and profiles validated; an unavailable or locked store fails closed with no value in any error; tampered and foreign values are not handed out; and **the real Windows Credential Manager** stores, reads, refuses another origin, lists and deletes -- with nothing of the value in any of Yavin's files. `extension_profiles_tests.rs`: create, select, rename, delete and their refusals; names, ids, limits; settings owned and per profile; corrupt profiles made valid and said. `extension_service_tests.rs` (`ext13_*`, through the inventory): switching the enabled set in one write and after a restart, uninstall forgetting profile entries; a profile never granting, and its dependency conflicts said and failing safe; settings per profile; corrupt and pre-EXT-13 inventories; concurrent switches whole; secrets needing the grant and staying with their extension, profile and workspace, refused when revoked or disabled, gone on uninstall and on profile deletion, never in Yavin's files; an update and a rollback keeping them, another origin or a rebuild (after a restart) not reading them; no store failing closed with nothing in plaintext anywhere, and a profile kept when its secrets cannot be deleted. `extension_host_real_tests.rs`: the real host, sandboxed, keeps a secret through `context.secrets` in the real Credential Manager -- no message the window gets holds the value or a secrets request; another extension without the grant is refused and the window told only the method. `extensions.test.ts`: the settings precedence; the profile store shows only what the native side answered. The UI test: profiles created, switched to (extensions reload), renamed and deleted from the Extensions view. **Removing each check fails them**: nine mutations (secret requests passed to the window; secrets without the grant; any origin reading a secret; an uninstall keeping secrets; secrets shared across profiles; deleting a profile keeping its secrets; selecting a profile not switching the enabled set; a missing active profile kept; workspace secrets shared across workspaces) are each caught.

**Migration.** The inventory gains `profiles` (absent: the default profile, with what was disabled); nothing else persisted changes. An older Yavin reading a newer inventory ignores `profiles` and, when it writes, drops the other profiles (their enabled sets and values); the active one's enabled set is kept. `globalState` is unchanged: values an extension put there before stay there -- Yavin does not move them into secrets (it cannot know which are), and an extension that wants them protected must move them itself.

**Limitations.** No secret store off Windows (secrets refused there). Credential Manager protects at rest and from other users, not from programs of the same user. Profile setting values have no editor in the Settings view yet -- they are set through the native command (`extensions_profile_setting`, `profileStore.setSetting`); the Extensions view manages profiles themselves. One active profile for the application.

### Profile settings and configuration UI (EXT-18)

The user-facing workflow over EXT-13's profiles. No state is added: profiles and their values stay the native inventory's, user and workspace values the settings registry's (IDE-03); the page keeps only edits not yet saved.

**Where.** The Extensions view shows the active profile at its top (**Profile** selector; switching reloads extensions with that profile's enabled set) and **Manage** (the profiles section: create, rename, delete). An installed extension's page has a **Settings** tab: the profile selector again, **Manage profiles**, and a choice of what to change -- **This profile** or **All profiles (user settings)**. Each setting shows its control (checkbox, number field with its bounds, text field, list), what it is **now and where that comes from** (this workspace, this profile, your user settings, or its default), and every level's value ("Default 4 · user 5 · profile 9"). Edits are drafts -- highlighted, counted ("2 unsaved changes"), checked as typed ("Must be a number from 1 to 10.") -- until **Save**; **Cancel** drops them; **Reset** stages removing the level's own value ("Will be reset: your user setting (5) applies."). While there are drafts the profile and the level cannot be switched under them. A value a profile keeps that is no longer valid (the extension changed what it declares) is said, not used, and can be reset. States: loading, no settings, saving, saved (`role="status"`), refused (`role="alert"`, every draft kept).

**Native correctness.** `extensions_profile_settings(id, profile, changes)` saves an extension's changes in one durable write, all or none: refused when `profile` is no longer the active one (`ProfileChanged` -- switched meanwhile, in any window), for a key the extension's listed copy does not declare (`UnknownSetting`), for a value its declaration does not accept (`InvalidSetting`: `extension_profiles::check_value`, the window's rules exactly -- boolean; a finite number within its bounds; one non-blank line of at most 1000 UTF-16 units; one of the enum's values), and when a value is no longer the one the change was made against (`SettingChanged`; each change carries the value it replaces). After `ProfileChanged` or `SettingChanged` the page reads the profiles again and keeps the edits, to be saved against what is there now. The single-setting `extensions_profile_setting` checks declarations and values too. Declarations are read from the copy `list` reports (installed or development, enabled or not); a declaration the window would refuse is none. User-level values are checked by the settings registry, as before.

**Runtime.** A change of the active profile's values reaches running extensions at once: `configuration.changed` for each of their keys whose profile value changed (before EXT-18 only user and workspace changes did; a profile change applied at the next activation). It is sent to every active extension whose setting changed, **whether or not it follows `onDidChangeConfiguration`**: the event is also what refreshes the values `getConfiguration` answers in the host. Before EXT-18 only extensions that followed it were sent it, so one that only called `getConfiguration` (Word Count) kept reading its values as they were at activation -- for user and workspace changes too. Listeners are still called only if it has any, and the native check of the event is unchanged. A profile switch reloads extensions, as in EXT-13.

**Isolation.** A setting is a value only: it grants nothing, changes no copy, signature record or enabled set, and a profile switch does not skip a grant, signature, dependency or sandbox check (EXT-07, EXT-09, EXT-10, EXT-12, EXT-13). Secrets are never settings and never in a profile's view or the inventory.

**Tests.** `extension_profiles_tests.rs`: declarations read as the window reads them (malformed ones ignored), values checked by its rules. `extension_service_tests.rs` (`ext18_*`): declared keys and valid values only, nothing written on refusal; a save all or none; a stale value and a switched profile refused, nothing saved; values per profile across a restart and switching; a value made invalid by an update kept, refused, and resettable; grants, signature records, copies, enabled set and secrets untouched. `extensionSettings.test.ts`: precedence, inheritance, the native rules, drafts as changes. `extensions.test.ts`: a profile change reaches the running extension, another's does not. UI tests on the mock: every control, validation keeping the value, Save, Cancel, Reset, user and profile levels; profiles switched from the view and the page with their own values; a stale save refused with the edit kept. The installed application: a profile value saved natively and used by the running extension in the same host, a second profile with its own, both across a restart.

### Approved future requirements (recorded at EXT-18; status updated at EXT-19, EXT-20 and EXT-21)

Approved for EXT-19 and later. **None of them is implemented yet**, and nothing here is treated as if it were:

- Executable legacy and adopted copies without `filesSha256` must eventually **require reinstallation**. **Done in EXT-19**: they do not run (Reinstall Required).
- **Protected trust-state storage** needs an explicit Windows threat model and adversarial verification before it is relied on. **Partly done in EXT-19**: authenticated records under a DPAPI-protected key, with the threat model below -- they resist changes made without the user's DPAPI keys, **not** a process running as the same user or an administrator. That remaining risk is a release decision (EXT-19, below).
- **Yavin registry metadata must be authenticated** before the registry is treated as a trusted source of executable extensions. **Done in EXT-20**: the index is signed (Ed25519) under a key pinned in Yavin's release, bound to the registry's base URL, fresh and never replayed; code is installed only from an index that verifies (below). It authenticates the registry, not publishers.
- **Open VSX registry verification does not prove publisher identity** (EXT-09), and must never be presented as if it did.
- **Unsafe downgrade behavior must be addressed** (an older Yavin refuses a newer inventory, but a build from before EXT-17 eventually rebuilds over it: EXT-17). **Addressed in EXT-21 for this build and later; not for builds already shipped** (below): this Yavin never moves, rewrites, migrates down or rebuilds over an inventory it cannot read, recovers what older Yavins set aside, and the installer refuses a downgrade. EXT-20 also refuses a downgraded or replayed _registry index_, which is a different thing.
- **Windows** remains the supported platform for executable extensions and extension secret storage.
- **Active** is the primary status of a running extension; an available update is a separate notice (EXT-16).

### Extension dependencies, API versioning and resolution (EXT-12)

`src/extension_dependencies.rs` (declarations, ranges, the API policy, the resolver), `extension_service.rs` (where they are enforced: `staged_with` → `resolvable`, `host_copy` → `load_requirements`, `authorize`), `extension_host.rs` (`prepare`: dependencies load first), `manifest.ts` (the window's reading of the same declarations).

**Before EXT-12** the window alone knew about dependencies and the API (`manifest.ts`, the registry's activation order): a hand-written range reader, `extensionDependencies` as a list of ids, nothing native -- a renderer that believed otherwise could have the host load an extension for another API, or before what it needs. Now every decision is native; the window's reading is for display and ordering, and must agree.

**The API policy.** Yavin provides extension API **2.0.0** (`EXTENSION_API`, the same in `extension_dependencies.rs` and `manifest.ts` -- a test reads both). An extension states the API range it supports in `engines.yavin`; **an extension with code must** (a missing, malformed or non-string range is refused, never taken for "any"); a declarative one (themes, snippets, nothing runs) may omit it. It is compatible when `EXTENSION_API` satisfies its range -- an extension's own version, or a package's, proves nothing. A future API (`^3.0.0`), an older major (`^1.0.0`), a later minor (`^2.1.0`) or a pre-release of a later one are refused, natively, at install and at every load -- the same check for a development sample, an installed package or a converted VS Code package (whose generated manifest states `^2.0.0`). **Compatibility policy:** within a major, an API version only adds (an extension for 2.0 runs on 2.x); a method is deprecated in a minor version (documented, still served) and removed only in the next major, which extensions stating the old major are then refused by. No method is deprecated today.

**Declarations** (`declared`, strict):

| Field                                                                        | Meaning                                                 |
| ---------------------------------------------------------------------------- | ------------------------------------------------------- |
| `manifestVersion`                                                            | 1 (or absent); anything else refused                    |
| `engines.yavin`                                                              | the API range (above)                                   |
| `extensionDependencies: ["publisher.name"]`                                  | required, any version (the IDE-07 form, kept)           |
| `dependencies: {"publisher.name": "<range>"}`                                | required, in range                                      |
| `dependencies: {"publisher.name": {"version": "<range>", "optional": true}}` | used if installed, enabled and in range; never required |
| `incompatibilities: {"publisher.name": "<range>"}`                           | cannot run beside those versions                        |

Ids must be canonical (EXT-02's rule); an extension cannot name itself; an id is named once across the three (a duplicate, or one both required and incompatible, is refused); at most 64; unknown keys inside an entry are refused.

**Ranges** are the `semver` crate's `VersionReq` -- Cargo's, already in the workspace: `=`, `>`, `>=`, `<`, `<=`, `~`, `^`, wildcards (`1.*`, `*`), comma-separated. Yavin's one rule on top: a **bare version means exactly that version** (`1.2.3` is `=1.2.3`, as npm and manifest authors mean it, not the crate's caret), and must be complete (`1.2` is refused, being ambiguous). npm's `||` and space-separated comparators are refused, not reinterpreted; control characters too (a trailing newline is not trimmed into validity). Pre-releases follow semver: `^2.0.0` does not admit `2.1.0-beta.1`; `>=2.1.0-beta.1` admits later pre-releases of 2.1.0 and 2.1.0 itself; `beta.9` sorts before `beta.10`. The window's reader (`satisfies`) knows a subset; a range it cannot evaluate is a warning there, decided natively.

**The resolver** (`resolve`) is pure: candidate metadata in, a plan or a conflict out -- no network, no disk.

- **Candidates.** For an id that is installed, only its installed copy (enabled or not): a dependency is **never installed, replaced, updated, downgraded or enabled** to satisfy another. For one that is not installed, its available versions, newest first (semver order). For the extension being installed, its available versions only. A candidate is unusable -- and why is kept -- if its API is incompatible, it is installed but disabled, or the caller says so (an untrusted signature, another platform).
- **Search.** Requirements are taken in order: the root's, then each chosen version's own (by id); for each, the first candidate in order that is in range, usable and not incompatible with what is chosen (either side's `incompatibilities`) is chosen, and if a deeper requirement then fails, the next. Deterministic: the same input in any order gives the same plan (a test reverses and rotates it 20 times; generated graphs are compared reversed). Bounded: at most 100 000 candidate versions are tried (`TooComplex`) -- a test builds an exponential graph and is cut off in well under 10 s; a graph of 60 dependencies × 3 versions resolves in milliseconds.
- **Then:** no cycle among required dependencies (`DependencyCycle`, with the path `a → b → a`); an optional dependency that would close one is not used (a note), nor one installed outside its range or not installed (notes); no installed, enabled extension broken by a version the plan puts in place (`WouldBreakDependents`: _acme.base 2.0.0 would break acme.app 1.0.0, which needs acme.base ^1.0.0_), and none incompatible with it.
- **The plan:** every chosen version, what would be installed -- dependencies before what needs them, ties by id -- and the notes.
- **Conflicts** say which requirement failed and why each candidate was rejected: `DependencyMissing` (nothing installed or available), `DependencyConflict` (_acme.app needs acme.base ^2.0.0: acme.base 1.4.0 is not ^2.0.0_; _…: it is installed but disabled_; _…: its signature is not verified_; _…: it needs extension API ^3.0.0_; two dependents wanting different majors; an incompatibility).

**Enforcement, natively:**

1. **Install and update** (`staged_with`, after EXT-09's signature check and EXT-07's permission check, before the operation is staged): the declarations, the API, and a resolution of the package against every listed copy (installed and development, enabled or not). Anything the plan would install besides the package itself is `DependencyMissing` -- **dependencies are not installed automatically**. Any refusal aborts the operation: nothing is staged, the inventory, grants, signature records and the running copies are as they were (each test compares the inventory before and after). EXT-09's verification of every package, dependency or not, is unchanged; no grant or trust record moves to another copy (EXT-07, EXT-09).
2. **Load** (`host_copy`): the manifest of the very copy, read natively -- the window sends only an id -- must declare validly, state a compatible API, and have every required dependency listed, enabled, in range and itself API-compatible (`DependencyUnavailable`). The copy carries what it needs (`HostRequirement`).
3. **Order** (`prepare`): a required dependency with code must already be loaded **in the same host**, at a version in range (`DependencyNotLoaded`) -- so a dependent never runs before what it needs, a cycle can never load, and a dependency loaded in another window's host does not count (EXT-11: hosts are not shared). A refused load records nothing: the right order afterwards works.
4. **Every request** (`authorize`): a required dependency disabled, uninstalled, or replaced by a version out of range refuses the dependent's code at once (`DependencyUnavailable`) -- its own grants and copy untouched.

**Lifecycle when a dependency changes.**

| Event                                         | What happens                                                                                                                                       |
| --------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| disabled                                      | allowed (the user's); the dependent's requests are refused at once, it does not load again; the window shows it Unavailable (dependencies)         |
| uninstalled                                   | the same                                                                                                                                           |
| updated within every dependent's range        | allowed; dependents keep running (they are reloaded as the host reloads)                                                                           |
| updated out of an enabled dependent's range   | **refused** (`WouldBreakDependents`), nothing changes; with the dependent disabled, allowed -- it then cannot load until its dependency fits again |
| rolled back (an update's registration failed) | the previous copy, which every dependent accepted, is restored (EXT-02); dependents load and act as before                                         |
| crashed                                       | dependency and dependent share their window's host: both end, and are reloaded together, dependencies first (EXT-08)                               |
| optional dependency missing or out of range   | the dependent installs, loads and runs; it is just not ordered after it                                                                            |

Installation-level dependencies (what must be installed for an install to proceed) and runtime ones (what must be loaded in the host before a load) are the same declarations, checked at those two points.

**Tests.** `extension_dependencies_tests.rs`: ranges (exact, caret, tilde, comma ranges and their inclusive/exclusive bounds, wildcards, `^0.x`), pre-releases and their order, fifteen malformed ranges refused; declarations (required, optional, incompatible; twenty-one malformed, duplicate and self declarations refused; too many); the API policy (future, older, later-minor and pre-release ranges refused; code without a range refused; the renderer's constant the same); the resolver (installed dependencies, missing required and absent or out-of-range optional ones, never replacing/downgrading/enabling, untrusted and API-incompatible candidates with their reasons, newest-first backtracking and dependency-first install order, determinism under reordering, direct, indirect and optional cycles, conflicting constraints and incompatibilities in both directions, an update breaking a dependent -- and not when compatible, disabled or optional); forty generated graphs (every chosen version satisfies every requirement; install order respects them; the same plan reversed); a pathological graph cut off; a wide graph quickly. `extension_service_tests.rs` (`ext12_*`, through the real pipeline): missing, out-of-range and disabled dependencies refused with nothing changed; optional absent installs; a breaking update refused and the record unchanged, a compatible one installed, a breaking one allowed only with its dependent disabled -- which then cannot load; incompatible APIs and invalid declarations never installed; a cycle among copies refused; a failed verification and a rollback keeping the graph whole; loads and every request checking the API and dependencies natively (disabled, uninstalled). `extension_host_real_tests.rs`: the real host refuses a dependent loaded before its dependency, then loads both in order, and refuses the dependent when its dependency is disabled mid-session; a dependency loaded in another window's host does not count. `extensions.test.ts`, `marketplace.test.ts`: the window reads the same declarations and refuses code without an API range; the new refusals' messages. **Removing each check fails them**: ten mutations (installs skip the graph; loads skip the API and dependencies; requests skip dependencies; a dependent loads before its dependency; any API accepted; a bare version read as a caret; installed dependents not checked; cycles not checked; installed dependencies replaceable; incompatibilities ignored) are each caught. An eleventh -- removing Yavin's own refusal of `||` -- is not: the `semver` crate refuses `||` itself, so that check is a second line, not the only one.

**Migration.** Every manifest Yavin ships and every registry package states `engines.yavin: ^2.0.0`; one with code and none -- only possible for a hand-made development sample or package -- is now refused at load and install. `extensionDependencies` keeps its meaning. Nothing persisted changes.

**Limitations.** Dependencies are not installed automatically: neither Yavin's index nor Open VSX's records (for Yavin's purposes) publish a version's dependencies, so there is nothing trustworthy to plan from before downloading; the resolver plans with available candidates (tested), and an install of what is missing is the user's, one package at a time, each verified. Breaking an enabled dependent by disabling or uninstalling its dependency is allowed (and fails safe), not refused. The window's own range reader is a subset with known gaps (it reads pre-release versions loosely); it decides nothing.

### Multi-window and session isolation (EXT-11)

`src/extension_host.rs` (`HostOwner`, `ExtHostSessions::{start_for, send_as, stop_as, stop_window, page_loaded, window_closed, workspace_entered, stop_all}`, `AppAuthority`), `src/lib.rs` (the page-load and window hooks, the workspace switch), `src/services/extensions/transport.ts` (listening as its own window).

**What Yavin supports today.** One window per process: Yavin never creates a second window (`tauri.conf.json` declares one, `main`, and no code opens another), and a second launch of Yavin is a second process with its own native state. The rest of the native backend -- the open workspace, Workspace Trust, terminals, language servers, debug sessions, Local Git -- is still one per application. So **multiple windows are not supported**, and EXT-11 does not add a way to open one. What it does is make the extension system's ownership native and per window, so that it is not the part that assumes one window -- and so that every assumption it does make (one workspace per application) fails closed.

**Identities and how they relate.**

| Identity             | What it is                                                                              | Who says so                                                                                     |
| -------------------- | --------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| Application instance | the Yavin process                                                                       | the OS: sessions, hosts and windows never cross processes                                       |
| Window               | the webview's label (`main`)                                                            | Tauri, from the IPC call (`tauri::Webview` in each command) -- never a value the renderer sends |
| Page generation      | per window, raised whenever its page starts loading (a reload)                          | native (`on_page_load`)                                                                         |
| Host owner           | (window, page generation): `HostOwner`                                                  | native                                                                                          |
| Workspace            | the root Yavin had open when the host started                                           | native (`Workspace` state)                                                                      |
| Host session         | a number, never reused in the process, bound to its owner, workspace, process and pipes | native                                                                                          |
| Host process         | the sandboxed process (EXT-10): its own AppContainer token and job                      | the OS                                                                                          |
| Host generation      | the window's `init` stamp (workspace generation × 1000 + n), checked on every message   | native (the first `init`, EXT-08)                                                               |
| Extension copy       | the installed folder and version a load read (`HostCopy`)                               | native inventory (EXT-02, EXT-07)                                                               |
| Request              | (extension, requestId) within its session                                               | stamped by the host; pending ones tracked per session (EXT-10)                                  |

Session numbers are small integers, not secrets: what makes one window unable to use another's is the ownership check, not that it cannot guess the number.

**Ownership rules** (enforced natively, on every call):

- A host belongs to the window and page that started it. `ext_host_send` and `ext_host_stop` take the caller's identity from Tauri and refuse any other owner's session (`NotOwner`) -- another window, or an earlier page of the same window. A start the window's earlier page asked for after it reloaded is refused too.
- Events -- messages, logs, refusals, the exit -- go only to the owning window (`emit_to` its label); the renderer listens as its own window (`getCurrentWebviewWindow().listen`), so it never hears another window's hosts.
- Starting a host retires only its own window's other hosts (one host per window, EXT-08); concurrent starts are serialized (EXT-10), so a window ends up with exactly one, and different windows with one each.
- A window's page loading again ends what its earlier page started; the window closing ends its hosts and forgets its state (page generation, crash history). Nothing of another window is touched.
- Entering a workspace ends the entering window's hosts (an extension of A never runs on in B, IDE-08) **and any host started in another workspace than the one entered** -- because Yavin's native workspace is one for the application, such a host has lost its own. Another window's host in the workspace entered carries on. Independently, every request's authority checks that the workspace a host started in is still Yavin's (`WorkspaceChanged`), so a host that survived a switch for any reason cannot act in the new workspace.
- The crash backstop (EXT-10) is per window: one window's crash loop does not hold another's extensions off.
- Yavin exiting ends every host of every window -- a start under way finishes first (the start lock) and is ended with the rest -- and no host starts after it (`HostStopped`).

**Window-local and shared state.**

| State                                                                              | Scope                                                                   | Why                                                                                                         |
| ---------------------------------------------------------------------------------- | ----------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| Host process, session, pending requests, message budget, logs                      | the host's window                                                       | native session ownership                                                                                    |
| Commands, views, providers, decorations, themes, snippets, status, output channels | the window's renderer                                                   | each window is its own JavaScript realm: its registries are its own, and are removed with its host (EXT-08) |
| Installed copies, enabled/disabled, grants (EXT-07), signature records (EXT-09)    | the installation                                                        | native inventory: one for every window and every Yavin process; a revocation holds in every window at once  |
| Workspace Trust                                                                    | the application (one workspace)                                         | native                                                                                                      |
| Extension storage: `globalState`                                                   | per extension, the installation (the WebView2 profile's `localStorage`) | intentionally shared; another extension's is never readable (IDE-07)                                        |
| Extension storage: `workspaceState`                                                | per extension and workspace                                             | keyed by workspace id                                                                                       |
| Settings                                                                           | user and workspace scopes (IDE-03)                                      | the settings registry                                                                                       |

A window's renderer reads extension storage when an extension activates; two windows of one profile would not see each other's later writes until then (last write wins) -- one more reason multiple windows stay unsupported until storage is native.

**Migration.** Nothing persisted changes: sessions were never persisted, and the inventory, grants, signature records and storage keep their formats. A renderer that predates EXT-11 would not hear its hosts' events (they are no longer broadcast); the renderer and the native side ship together.

**Tests** (`extension_host_real_tests.rs`, the real host in its sandbox, two or three windows as native owners, each with its own event sink): two windows run the same extension and the same command independently, two hosts each sandboxed (EXT-10), and every event a window gets is one of its own sessions'; two windows hold different extensions, and one cannot reach the other's; another window's or an earlier page's sends, answers, stops and starts are refused (`NotOwner`), a stale generation is refused, a session that is not one is refused, and the real owner carries on; closing one window ends its host (reported once) and the other works, idempotently; restarting one window's host retires only its own, and one window's crash loop does not block another; concurrent starts give one host per window; entering a workspace ends only what it must; a trust revocation holds in every window and lifting it restores both; exiting during a start and a running request ends every host once and starts nothing after. A unit test binds a host to its workspace. **Removing each check fails them**: nine mutations (any window may speak to a host, a start retires every window's hosts, crashes counted for the application, crashes recorded under one key, closing a window ends every window's hosts, an earlier page may still start hosts, hosts start after exit, entering a workspace ends every host, a host acts in any workspace) are each caught.

**Limitations.** No second window can be opened, so no packaged multi-window test exists; the window events' routing (`emit_to`) is Tauri's, verified by reading its filter and by the packaged single-window tests still receiving their host's events, not by a second window. The native workspace, trust, terminals, language servers, debug sessions and Local Git are still application-wide. Extension storage lives in the renderer's `localStorage` (shared by a profile's windows, not synchronized between them).

### Extension signature verification and package trust (EXT-09)

`src-tauri/src/package_trust.rs` (verification, the trust store), `trust_anchors.json` (the pinned keys), `openvsx.rs` (where it is enforced), `extension_service.rs` (where the result is kept), `src/services/extensions/signature.ts` (what it is called).

**The protocol, as Open VSX implements it** (read from the server, `github.com/eclipse-openvsx/openvsx`: `server/src/main/java/org/eclipse/openvsx/publish/ExtensionVersionIntegrityService.java` and its `SignatureKeyPair` entity, and checked against a live package on 2026-10-18):

- The registry has **one active Ed25519 key pair** (RFC 8032, generated with BouncyCastle) with a UUID `publicId`; its public key is served as an SPKI PEM at `/api/-/public-key/{publicId}`.
- For each version it signs **the whole `.vsix` file, byte for byte** (pure Ed25519, no pre-hash, no context) and publishes `<id>-<version>.sigzip`: a ZIP whose `.signature.sig` is the raw 64-byte signature. Its `.signature.manifest` (per-entry SHA-256, entry names base64) is **not signed** and Yavin does not read it; `.signature.p7s` is empty.
- A version's record names both: `files.signature` (the `.sigzip`) and `files.publicKey` (the key's URL, whose last segment is the key id).
- **Rotation:** the registry deactivates its key pair and creates a new one; versions signed before keep their old signature unless re-signed. **Revocation** is not published by Open VSX at all.
- There are **no publisher keys**: every package is signed by the registry. The `vsce-sign` tool verifies the same thing.

Empirically: `redhat.vscode-yaml` 2.1.2026101708 (SHA-256 `e1897f3a…99ae`) verifies under key `14ccb407-4e79-41ed-be5a-6d608325c45a` with the whole file as the message, and fails with any byte changed. An ignored test does the same live (`cargo test -p yavin-ide --lib live_open_vsx_signature -- --ignored`).

**The trust model** keeps apart what each check shows:

| Check                                    | Shows                                                                        | Does not show                                        |
| ---------------------------------------- | ---------------------------------------------------------------------------- | ---------------------------------------------------- |
| HTTPS to the registry (EXT-06)           | the answer came from that host                                               | that the host is honest                              |
| SHA-256 against `files.sha256` (EXT-03)  | the bytes arrived as the registry holds them                                 | anything the registry could change -- it serves both |
| Ed25519 signature under a **pinned** key | the bytes are what the holder of that key signed: the registry's publication | who wrote the extension                              |
| Key id from `files.publicKey`            | which pinned key to try                                                      | nothing: a key the response serves is never trusted  |
| Publisher identity                       | --                                                                           | not established: Open VSX has no publisher keys      |

**Trust anchors** are compiled into the binary (`include_str!("trust_anchors.json")`): never fetched, never taken from a response, never changed at run time. The file has a `schema` and a `revision` (raised with every change); each anchor has its `registry` origin, `keyId`, `algorithm` (`ed25519` only), `publicKey` (SPKI PEM, exactly the 12-byte Ed25519 prefix and 32 bytes), `scope` -- `registry` (namespaces `["*"]`: the registry signs everything) or `publisher` (named namespaces only, for a registry that ever has publisher keys) --, `status` `active` or `revoked`, an optional `notAfter` date, `added` and a non-empty `provenance`. Anything else in it -- an unknown field, a duplicate key, a non-HTTPS registry, a malformed key or date -- makes the whole store unreadable, and then **nothing verifies** (`VerificationUnavailable`): fail closed.

- **Provenance of the one anchor:** open-vsx.org's active key, fetched over HTTPS from `https://open-vsx.org/api/-/public-key/14ccb407-4e79-41ed-be5a-6d608325c45a` twice (identical), checked to verify a live package, reviewed, and committed. That is trust on first use at build time: it is as good as that fetch and that review. A key the registry serves later is not used.
- **Rotation** is a new anchor in a Yavin update (a new key id; the old one can stay active for older versions, or be marked `revoked`). Until Yavin ships the new key, packages signed with it are `UntrustedKey` and refused -- the safe failure. Versions signed only with a key Yavin never pinned are refused too.
- **Revocation** is `status: "revoked"` (refused: `KeyRevoked`); `notAfter` ends an anchor at a date (`KeyExpired`). Neither changes what is already installed: the record says what was found when it was.
- **Binding:** an anchor belongs to one registry origin; a key pinned for open-vsx.org verifies nothing from a mirror, and a mirror with no pinned key installs nothing (fail closed). A `publisher` anchor verifies only its namespaces (`WrongNamespace`).

**Statuses** (`SignatureStatus`): `registrySigned`, `publisherSigned` (the only two that are trusted), `missing`, `invalid`, `unknownKey`, `keyRevoked`, `keyExpired`, `wrongNamespace`, `malformed`, `unavailable`. `verify` decides them in this order: a store that does not read; no signature; no key id; no pinned anchor with that id for that registry; revoked; expired; another publisher's; a signature entry that is not exactly 64 bytes in a `.sigzip` of at most 16 entries and 4 MiB; then `verify_strict` over the package bytes.

**Enforcement** is native, in `openvsx::download`, after the SHA-256 check and before the archive is validated or handed to the inventory: the `.sigzip` is fetched under the same rules as the package (inside the registry, redirects checked, size-bounded), the key id is taken from `files.publicKey` only if that URL is on the registry, and the downloaded file -- the very bytes then unpacked -- is verified: it is read once, and the signature is checked over the same bytes whose SHA-256 was just compared (EXT-15; a file that changed in between is `IntegrityFailed`). Anything but trusted is refused with its code (`SignatureMissing`, `SignatureInvalid`, `UntrustedKey`, `KeyRevoked`, `KeyExpired`, `SignatureMalformed`, `VerificationUnavailable`) and nothing is staged, so **an update that fails leaves the installed version, its grants (EXT-07) and its running session (EXT-08) as they were.** The renderer only names a package source; nothing it sends (a `verified` flag, a signature) is read.

**The record** (`SignatureRecord`: status, registry, key id, namespace, the package's SHA-256, the store's revision) goes from `stage` to `staged_with`, which refuses one whose SHA-256 is not the staged package's, then into the copy's inventory entry. A listing reports it only for the copy whose SHA-256 it names, and only if it fits that copy's source (EXT-15): a trusted record only for an `openvsx <url>` copy whose origin it names; for Yavin's registry or a file, only an unsigned one naming that registry's origin or `file`. A record from Open VSX is never shown for a copy from anywhere else. A copy installed before EXT-09, adopted, or rebuilt by recovery (EXT-02) has **no record** -- never taken for signed; restoring from the last-good copy keeps the records as they were. Yavin's registry and files record `missing` (they are not signed; their integrity is the index's SHA-256, or the user's choice).

**Installed bytes (EXT-15).** The signature and checksum authenticate the archive. The files unpacked from it are bound to it by the copy's `filesSha256`: a digest of every file's `/`-path, size and SHA-256, in path order (`extension_package::tree_digest`; links, reparse points and anything that is not a plain file are refused, and so is more than 10,000 files or 256 MiB). It is computed over the staged files at commit, before they are renamed into the store, and checked whenever the copy is listed or used. The check is memoised per folder by a fingerprint of paths, sizes and modification times, so it is recomputed only after something changes. If a file is changed, added or removed, the copy is not the one that was verified. It is not used: its intact previous copy is, as a recovery; otherwise it is broken. It is not listed as signed, and its code does not load (`host_copy`). It is used again once its files are as installed. A store folder is `<version>-<sha8>` unless an active or previous copy already holds that name for a package with a different full SHA-256 (a 32-bit prefix collision). The new copy then gets `<version>-<sha256>` and the old copy is never reused for other bytes. A rebuild recognises both names. A copy installed before EXT-15, adopted, or rebuilt has no `filesSha256`: what it may do is EXT-17's policy (below).

**What the user sees** (an installed extension's page, Requirements → Signature):

- `registrySigned`: "**Signed by open-vsx.org** -- Exactly the package open-vsx.org published: its signature verifies under the key Yavin pins for open-vsx.org (key …). That does not verify the publisher's identity -- open-vsx.org signs every package it hosts."
- `missing`: "**Unsigned**" -- from a file, "Yavin checked that it is a valid package, not who made it"; from Yavin's registry, "Yavin checked its SHA-256 against … index, which shows it arrived intact, not who made it."
- no record: "**Not recorded** -- no signature check is on record for this copy … Reinstall it to check it."
- A refused install: "… is not signed by its registry", "… signature does not match the package", "… signed with a key Yavin does not trust", "… no longer trusts", "… could not be read", "… could not be checked; … Try again later." -- each "it was not installed."

A checksum is never called verification, and nothing says "verified publisher".

**Dependencies.** `ed25519-dalek` 2.2 (`default-features = false, features = ["std"]`: verification only, no key generation, no `rand` in the build; `verify_strict` rejects small-order keys and non-canonical signatures) and what it compiles in (`cargo tree -p ed25519-dalek -e normal`): `curve25519-dalek` 4.1.3 (with `curve25519-dalek-derive`), `ed25519` 2.2.3, `signature` 2.2, `subtle` 2.6, `zeroize`, and `sha2`/`digest`/`cpufeatures`, which the workspace already had. `Cargo.lock` also lists `fiat-crypto`, `pkcs8`, `spki`, `der`, `const-oid` and `rand_core`: optional features left off, not compiled (the PEM is matched against the fixed SPKI prefix, not parsed by `pkcs8`). `base64` 0.22 was already in the workspace. These are the de facto standard Rust Ed25519 implementation (dalek-cryptography, BSD-3-Clause; the RustCrypto crates Apache-2.0/MIT). No cryptography is implemented here.

**Tests** (fixed keys, seeds `[7; 32]` and `[9; 32]`, no network): `package_trust_tests.rs` -- RFC 8032 test vector 1; the pinned store reads; only the signed bytes under the pinned key verify (one changed package byte, one changed signature byte, another key, the anchor of another registry); unknown, revoked, expired, other-publisher keys; rotation (a new anchor; the old one revoked); missing and malformed `.sigzip`s (no key named, not a ZIP, no signature entry, 63 or 65 bytes, base64 text instead of raw bytes); every malformed store verifying nothing. `openvsx_tests.rs` -- through the real installer against the fake registry: a signed install records `registrySigned`, the key id and the copy's SHA-256; a missing, tampered, other-key, unknown-key, unreadable, unserved, off-registry-key, or other-bytes signature is refused with its code and the installed version and inventory are unchanged; with no anchor for the registry, an anchor for another registry, a revoked anchor or no readable store the same package is refused, with a `verified: true` in the request ignored. `extension_service_tests.rs` -- a record for other bytes is refused when staged and not listed for another copy; the last-good restore keeps records; a rebuild has none. `signature.test.ts` -- the wording (a checksum is never "verified"); `marketplace.test.ts` -- the error codes; the UI test shows the state on an adapted VS Code extension's page. **Removing enforcement fails them:** each of ten mutations (the install ignoring the verdict, any signature verifying, revocation, expiry, namespace scope, key-id choice, a missing signature passing, the staged binding, the listed binding, a rebuild keeping a record) makes at least one test fail.

**Limits.** Publisher identity is not established (Open VSX has no publisher keys). The files binding detects changes to a copy. It cannot stop someone who can write Yavin's extensions folder: that person can also rewrite the inventory, including `filesSha256` and the signature records. Copies without `filesSha256` (from before EXT-15, adopted or rebuilt) are not checked; EXT-17 says so, never shows them signed, refuses a rebuilt copy's code, and binds a copy when it is reinstalled. The anchor is trust on first use at build time. A new Open VSX key needs a Yavin update before its packages install. Open VSX publishes no revocation; Yavin's is by update. Yavin's own registry is unsigned. The `.signature.manifest` is not checked (it is not signed, and the whole-file signature covers every entry).

### Installed-extension inventory (EXT-02)

One native writer, `ExtensionService` (`extension_service.rs`), owns what is installed. Its record, `<app local data>/extensions/inventory.json`, is the single source of truth: the renderer's registry is built from its listing (`extensions_list`), and the extension host loads code only from the copy it chooses (`host_copy`, the same choice the listing reported). Discovery (`extensions.rs`) only reads manifests in a folder; it no longer decides anything.

```text
 extensions/inventory.json                  the record (version 1), replaced whole and durably
 extensions/.store/<id>/<version>-<sha8>/   immutable installed copies (<version>-<sha256> on a prefix collision, EXT-15)
 extensions/.staging/<operation>/           one folder per install operation in flight
 extensions/<folder>/                       IDE-09 installs, adopted where they are
```

**Record** (per canonical id): `active` and `previous` copies -- each `{version, folder, sha256, source, installedAt, signature?, filesSha256?, unchecked?}`, `source` being `registry <url>`, `openvsx <url>`, `file` or `unknown` (adopted) -- `broken` (why the active copy cannot be used when there is nothing to fall back to) and `replaced` (the copy an intact previous one took the place of, and why: EXT-17). Beside them: `disabled` (ids, installed or development alike), `operations` in flight (`{id, version, source, state: staging | staged | committed, sha256, before}`), and the last 20 `recoveries`. A folder recorded there must be one plain folder of the root or `.store/<id>/<key>`; anything else (a tampered file) is reported broken and never used or deleted. Records whose id breaks the id rule, and operations whose key is not one Yavin makes, are dropped when the file is read (recorded as a recovery), so nothing recorded can name a path. The file is written through `durable::write_durably` (temporary file, flush, rename over); an unreadable one is kept as `inventory.json.corrupt-<ms>.bak` and the inventory rebuilt from the folders; one from a newer Yavin is kept aside and every operation refused (`InventoryUnsupported`) -- on every start: nothing is restored or rebuilt over it (EXT-17). A change that cannot be written changes nothing, in the file or in memory.

**Identity.** One rule, `ide_workspace::extension_id` in Rust and `identity.ts` in the renderer, tested against the same cases (`identity.cases.json`): `publisher.name`, each part 1 to 50 of `a-z`, `0-9`, `-`, not starting with `-`. Ids compare case-insensitively: an id Yavin is asked about is folded (ASCII only), while a manifest's own id must already be lower case -- the manifest validator, the package reader, the host protocol and the inventory all use it.

**One operation per id, one lock.** Every change -- install, update, rollback, uninstall, enable/disable, recovery, cleanup -- takes the service's lock, which is not held while a package downloads. An operation owns its staging folder; nothing else deletes it. A second install or an uninstall of an id with an operation in flight is refused (`Busy`) -- downloading, or staged or committed and waiting for its window, which takes milliseconds between steps. Only an operation abandoned for 60 s (its window was reloaded) is ended by the next one: a staged one discarded, a committed one kept; its window then fails cleanly. What is installed is never changed by ending one. Listing never deletes anything.

| Step     | What happens                                                                                                           | Atomic as                         | If Yavin stops here                             |
| -------- | ---------------------------------------------------------------------------------------------------------------------- | --------------------------------- | ----------------------------------------------- |
| `begin`  | operation recorded `staging`, its folder made                                                                          | one inventory write               | discarded at the next start; old version intact |
| download | into `.staging/<op>/`, verified, unpacked into `files/`                                                                | --                                | the same                                        |
| `staged` | the unpacked manifest must be the id and version; operation `staged` with the package SHA-256                          | one inventory write               | the same                                        |
| publish  | the staged manifest read again and checked; the files digest taken; `files/` renamed to `.store/<id>/<version>-<sha8>` | one rename on one volume          | the new copy is unreferenced and deleted        |
| switch   | the record points at the new copy, the replaced one becomes `previous`; operation `committed` with `before`            | one inventory write               | kept: the inventory already chose the new copy  |
| `finish` | keep: the operation ends, copies only `before` used are deleted; roll back: `before` restored, the new copy deleted    | one inventory write, then deletes | a committed operation is kept                   |

The commit's id is the staged manifest's; the renderer's id must only name the same extension, and a staged manifest changed on disk is refused. A store copy is never overwritten: an unreferenced folder of the same name is an interrupted publish and is replaced; a referenced one is reused only for the same full SHA-256 (EXT-15).

**Recovery** runs once per process, when the inventory is first read -- before any operation of that process exists, so it never touches one in flight. It is idempotent: interrupted `staging`/`staged` operations are discarded, `committed` ones kept; IDE-09's `.previous/<id>-<token>` is moved back only when nothing has taken its place; staging folders and store copies nothing references are deleted. Each action is recorded in `recoveries`.

**A damaged or missing inventory.** Deleting what the inventory does not reference is right only when the inventory is the real one. Every save therefore writes it twice, durably and in order -- `inventory.last-good.json`, then `inventory.json` -- so the last-good copy is never older -- and never newer by a change that failed: if the inventory's own write fails, the last-good copy is put back as it was. When `inventory.json` is missing, malformed or truncated and anything was installed by an inventory (`.store` or `.staging` is not empty, or a last-good copy exists):

1. the damaged file is kept aside (`inventory.json.corrupt-<ms>.bak`), and the inventory is **restored from the last-good copy** -- records, disabled states, grants -- and written at once;
2. if the last-good copy cannot be read either (it is kept aside too), the inventory is **rebuilt** from the store copies that validate: a canonical id, a plain folder inside `.store/<id>/` (not a link) named `<version>-<sha8>` (or `<version>-<sha256>`), whose manifest is that id at that version. The newest is recorded active, the next its previous; each extension is recorded **disabled** -- what was enabled is not known -- with no grant (its permissions are allowed again by the user). Everything else -- folders that do not validate, a third or older copy, staging -- is **moved, not deleted**, into `.unrecovered-<ms>/` (a dot folder: never swept, never discovered), for the user or support to inspect; a recovery note says what and where;
3. a last-good copy written by a newer Yavin, or one that cannot be read right now (locked), stops recovery with nothing changed (`InventoryUnsupported` / `InventoryUnavailable`): nothing is rebuilt over it.

A rebuild is idempotent and safe to interrupt: each move is one rename, nothing is written until every move is done, and a rebuild run again finds what is left (tests stop it after a move and before the write). A missing inventory with nothing installed by one -- a first start, or IDE-09's root folders -- is adopted as before.

**Listing and duplicates.** A root folder the inventory does not know is adopted where it is (migration: `source: unknown`, the folder named after the id preferred, nothing copied, moved or deleted). Every other copy of a recorded id -- another root folder, or a development sample (debug builds only, never recorded) -- is listed as **shadowed** on that extension's entry, with its folder, version and why: an installed copy takes precedence over a development one; among development copies the first in folder order wins. The Extensions view shows one card per id, the shadowed copies named on the card and on the extension's Information tab. A folder whose manifest cannot be read, or whose id or version breaks the rule, is listed with the error and no id: it is never registered and can never be loaded. When the active copy is missing or unusable, the previous one is used if it is valid (recorded as a recovery); otherwise the install is listed as broken -- "Reinstall or uninstall it" -- and nothing is loaded from it.

**Enabled state** is the inventory's `disabled` list, written by `extensions_set_enabled`; the registry keeps a mirror for the window. The first listing brings in IDE-07's window-storage list once (`legacyDisabled`), after which that key is removed. Uninstall removes the id from the list, so a reinstall starts enabled; a Reload keeps it.

**Known limits.** A folder rename, not a directory flush, makes a publish durable on Windows (the standard library cannot flush a directory there). One previous version is kept as the fallback; older ones are deleted. A copy's folder can exceed `MAX_PATH` with deep packages (the standard library uses long paths). Install origin is recorded from now on; adopted IDE-09 installs are `unknown`. The registry URL is the user's setting, held by the renderer; only what its index says is trusted for a package.

**Package limits** (Yavin's own constraints set them: an entry point is at most 2 MiB, a manifest 64 KiB; the Hello World package is 2.4 KiB): 20 MiB compressed, 1000 entries, 16 MiB per file, 64 MiB unpacked, a 100:1 compression ratio per entry above 1 MiB -- each counted while reading, not taken from the archive's headers. _Raised at EXT-30_ from measured Open VSX packages ([audit, Part F](OPEN_VSX_COMPATIBILITY_AUDIT.md)): 32 MiB compressed, 5000 entries, 48 MiB per file, 128 MiB unpacked, the same 100:1 ratio, at most 400 bytes per entry name and 120 s to unpack; a VS Code package's `extension/package.json` at most 2 MiB. The installed-copy digest's own bounds (10,000 files, 256 MiB) stay above them. A refused package still leaves nothing behind.

**Platform packages (EXT-30).** A VS Code package built for one platform names it in `extension.vsixmanifest` (`<Identity TargetPlatform=…>`). It is installed only if that is this Yavin's (`extension_package::HOST_PLATFORM`, `win32-x64` for the MSI) or none (`universal`); anything else, `web` included, is `UnsupportedPlatform`, read before a file is written. From Open VSX, `openvsx::choose_variant` picks this platform's variant, else the universal one, from the version's `downloads`, and fetches its own metadata (`/api/{ns}/{name}/{platform}/{version}`); its checksum and signature are checked as any package's, and the package's own `TargetPlatform` must be the one chosen (`ManifestMismatch`). Choosing a variant decides nothing about trust.

**Enable / disable / uninstall / update.** Disable keeps the installation; the host stops the extension and removes its handlers, views' rows, providers and decorations; enable re-registers its contributions and it activates lazily. Uninstall asks first, and whether to delete its stored state (all workspaces) -- its settings values are kept; only extensions in Yavin's own folder can be uninstalled (a development build's repository samples cannot). Update is install over the running version, with the old one kept until the new one is registered, and then as the fallback (EXT-02).

**Statuses** shown: Installed, Enabled, Disabled, Activating, Active, Failed, Incompatible (with the reason, e.g. "This extension requires Yavin API 3.0.0"), Update Available, Untrusted, Host Unavailable, Unavailable (dependencies), and Installing / Updating / Uninstalling with their phase. Host generations, request ids and process state are under **Runtime diagnostics** (the view's ⋯ menu), not in the normal view. Errors are one sentence ("Could not install Python Tools.", "The extension marketplace is unavailable."); the technical detail is behind Details.

**Offline.** Installed extensions are the registry's and keep working; recommendations, search and details say the marketplace is unavailable, with Retry.

**Caching.** The index (metadata, categories, recommendations) is cached for an hour in memory and in the window's storage, keyed by cache version, index schema, provider and registry URL; Refresh drops it. Icons and documents are cached in memory for the window. Packages are never cached.

**Settings** (user scope only, so a project's workspace settings cannot redirect the marketplace): `extensions.marketplace.registryUrl` (empty: Yavin's registry), `extensions.autoCheckUpdates` (check at startup; updates are never installed automatically), `extensions.showRecommendations`.

**Command palette.** Extensions: Open Extensions (Ctrl+Shift+X), Search Extensions, Check for Updates, Installed Extensions, Recommended Extensions, Reload, Enable, Disable, Uninstall. The Activity Bar's Extensions icon shows the number of available updates (recommendations never badge).

**Trust.** Browsing and downloading metadata are allowed in any folder; installing is allowed (it runs nothing); running an installed extension's code needs a trusted folder, as in IDE-08 -- unless its manifest declares `capabilities.untrustedWorkspaces`, which is limited mode. An extension that does not declare it says **Untrusted** in an untrusted folder; one that does shows its ordinary runtime status with a **Limited Mode** notice beside it, because its code is running.

### Strict integrity and protected trust state (EXT-19)

**Policy.** An extension's code runs only when its installed copy (1) has a files digest made when its verified package was put in place (EXT-15), (2) still has those files, and (3) has an **authenticated trust record** that verifies under Yavin's trust key. Anything else is refused natively in `host_copy`, with why: `IntegrityUnverified` (never checked: legacy, adopted, rebuilt), `TrustStateInvalid` (a record missing, changed, made with another key or in another format), `TrustStateUnavailable` (no trust key can be used). Declarative contributions (themes, snippets) are data, applied as before; they are not code.

**Threat model.**

| Attacker                                                                                                                                                                                                                                                                                        | What it can do                                                                             | Protected?                                                                                                                                                                                                                                                                                                                                                                |
| ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Changes the extensions folder **without the user's DPAPI keys** -- the inventory edited offline or from another account, a profile copied to another machine, a tool or person rewriting the JSON (a digest and a signature record made to match changed files), records swapped between copies | rewrite files and inventory                                                                | **Yes.** A record is an HMAC-SHA256 of the copy's id, version, folder, package SHA-256, files digest, source and signature record (plus its format and key id), under a key only this user's logon unwraps. Without it no record can be made: every such change fails closed. Tested adversarially (`ext19_*`).                                                           |
| A process **running as the same user**                                                                                                                                                                                                                                                          | everything Yavin can: call DPAPI to unwrap the key, rewrite files and records consistently | **No.** DPAPI binds the key to the user, not to Yavin: any of that user's processes can unwrap it. Windows offers no user-mode boundary between two processes of one user without a separate, more privileged principal (a service under another account holding the key, with an IPC protocol that authenticates Yavin) -- a different architecture, not attempted here. |
| An **administrator**                                                                                                                                                                                                                                                                            | anything                                                                                   | **No**, by definition.                                                                                                                                                                                                                                                                                                                                                    |

**Release-blocking decision (open).** If Yavin's release threat model requires that same-user malware cannot make an altered extension run, this module does **not** meet it, and the release is blocked until a privileged key holder is designed, built and adversarially tested. If the release threat model treats same-user compromise as out of scope -- as editors and browsers generally do -- EXT-19's boundary (offline and cross-account tampering, swapped or forged records, damaged state) is the claim, and nothing more is claimed.

**The key.** 32 bytes from the system RNG (`BCryptGenRandom`), kept DPAPI-protected (current user, Yavin's own entropy, no UI) in `<extensions>/trust-key.dpapi` -- never in plaintext on disk -- and identified by the first 16 hex digits of its SHA-256. It is made once, atomically: written beside, then hard-linked into place only if none is there, so two Yavins starting together agree on one (tested with eight concurrent starts). **Failure behaviour:** a key file that cannot be unwrapped (another user or machine, damage) is kept aside as `trust-key.dpapi.unreadable-<ms>.bak` (never deleted), a new key made, and the fact recorded as a recovery; every record made under the old key then fails (`key`) until its copy is reinstalled. A deleted key is the same. With no protected store at all (a platform without DPAPI), installs still work but no code runs (`unavailable`). **Recovery** is reinstalling: the package verified again, its files compared with the copy in place, and a new record made. **Rotation** is a new key followed by reinstalls -- there is no re-sealing of old records without re-verifying the files. HMAC is the RustCrypto `hmac` 0.12 crate (beside `sha2`); tags are compared in constant time.

**Where records are made and checked.** Made only where Yavin has just verified a package and digested its files: a commit, and a reinstall that binds a copy already in place (EXT-17). Never by a migration (version 2 → 3 adds the field and nothing else: copies from before EXT-19 have none and need a reinstall), a rebuild, an adoption or a last-good restore (which keeps records as they were, each still checked). Checked whenever a copy is listed and before its code is given to the host: the active copy, and a fallback on its own record. Profile settings, permission grants, the enabled state, the window's state and cached listings play no part in it.

**What the user sees.** A copy that may not run has **Reinstall Required** as its status, saying why ("It was installed before Yavin checked installed files…", "Yavin's record of its verified files does not match it…", "…was made with a trust key this Yavin does not have…"), and its page a note with **Reinstall**; with no usable trust key it is **Not Verified** and no reinstall is offered (it would not help). Running it is refused with the native reason. A copy whose files changed is listed under **Not loaded** with the reason, and installing it again from its card replaces it. Nothing is shown as verified or signed before the native side says so.

**Tests.** `extension_trust_tests.rs`: a record binds every fact, its key and its format (each changed: refused; another key's tag with this key's id: refused); the key DPAPI-protected, reused across starts, a damaged one kept aside and replaced; eight concurrent starts agreeing on one key. `extension_service_tests.rs` (`ext19_*`): an installed copy vouched for and running across restarts; files and digest changed together, a record removed or taken from another copy, the source, package digest, signature record, format or key changed -- each refused with its reason, nothing granted by enabling it, a reinstall vouching again; a lost or damaged key failing closed and recovered by reinstalling; no key store: installs work, no code runs; every unvouched path (version-1 legacy, version-2 without records, adopted, rebuilt) refused until reinstalled; a fallback checked on its own; rollback and an interrupted update keeping a vouched copy; two Yavins sharing one key. **Each fix proven:** eleven mutations (legacy copies run; adopted copies run; records not checked; a missing record accepted; the key id not checked; the format not checked; the source not bound; a reinstall not vouching; the fallback checked with the active copy's record; the host given code it may not run; a damaged key deleted) are each caught. UI tests on the mock and the installed application: legacy refused then reinstalled and run; a forged record refused natively and reinstalled; a lost key; changed files not loaded and reinstalled from the card.

**Not in this module.** Signed Yavin registry metadata (EXT-20). Publisher identity: an Open VSX signature still proves only that open-vsx.org published the bytes.

### Signed Yavin registry metadata (EXT-20)

**The gap.** EXT-19 made an installed copy's files and records authenticated, but what a copy was _installed from_ was not: Yavin's registry index (`registry/index.json`) was unsigned, and its SHA-256s authenticated packages only as far as the index itself was. Whoever could replace what Yavin downloaded -- the repository, GitHub's serving of it, a cache -- could replace a package and its checksum together, and Yavin installed it. EXT-20 signs the index and refuses, natively and fail closed, any executable install whose index does not verify.

**Protocol (version 1).**

| Part                   | Choice                                                                                                                                                                                                                                                                                                                                                                                      |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| What is signed         | The **exact bytes** of `index.json` as served, prefixed by the domain `Yavin.RegistryIndex.v1\0`. No canonicalization: what is verified is what is then parsed, so no two readings of one signature exist. The prefix keeps the signature from ever being valid for anything else.                                                                                                          |
| Algorithm              | Ed25519, verified with `ed25519-dalek`'s `verify_strict` (rejects non-canonical and small-order encodings). The only algorithm accepted: one named anything else is refused.                                                                                                                                                                                                                |
| Signature file         | `index.json.sig` beside the index: strict JSON `{schema: 1, registryId, keyId, algorithm: "ed25519", signature}` (base64, exactly 64 bytes), at most 4 KiB, unknown fields refused.                                                                                                                                                                                                         |
| Signed metadata        | The index itself carries `registryId`, `sequence` (an integer that only increases), `issuedAt` and `expiresAt` (dates; issued ≤ expires) -- all inside the signed bytes.                                                                                                                                                                                                                    |
| Trust anchor           | `src-tauri/src/registry_anchors.json`, compiled into Yavin (`include_str!`). Each pinned registry: its id, its **exact base URL** (not just the origin: another registry on the same host is a different registry), and its keys -- id, public key, `status` (`active` / `revoked`), `notAfter`, when added and where it came from. Nothing downloaded can add, change or remove an anchor. |
| Identity               | The signature's `registryId` and the index's must both be the anchor's id; the anchor is chosen by the base URL Yavin is downloading from. An index signed for another registry, or served from another base, is refused (`WrongRegistry` / unanchored).                                                                                                                                    |
| Freshness and replay   | An index past `expiresAt` is refused (`RegistryMetadataExpired`). The highest accepted `(sequence, sha256)` per registry is kept in `<extensions>/registry-state.json` (written durably, only after a verification, only raised): a lower sequence is a downgrade or replay, and the same sequence with other bytes is equivocation -- both `RegistryReplay`.                               |
| Malformed or ambiguous | Duplicate keys anywhere in the index are refused before it is read (a parser could take either value); so are a bad signature file, a missing or non-integer sequence, malformed dates, an unknown schema (`RegistryMetadataMalformed`, `SignatureInvalid`).                                                                                                                                |
| Offline and caches     | Every install fetches and verifies the index natively at that moment; nothing the window cached is trusted. Offline is `VerificationUnavailable`/`MarketplaceUnavailable`: nothing installed or changed. The window's cached listing is shown for browsing only.                                                                                                                            |

The check order is fixed (`registry_trust::authenticate`): an anchor for this base → a signature file → its strict reading → its registry id → the key (unknown, revoked, past `notAfter`) → the signature over the bytes → the bytes unambiguous → the metadata → the index's registry id → not expired → not a replay. Only a signature that verifies lets the bytes be parsed at all.

**Rotation, revocation, expiry and recovery.** Anchors change only with a Yavin release. _Rotation:_ a release pins the new key beside the old; the registry is re-signed with the new key; a later release may revoke or drop the old one. A Yavin that does not have the new key yet refuses the new index (`UntrustedKey`: "update Yavin to get the new one") and keeps everything installed. _Revocation:_ a key marked `revoked` is refused at once, whatever it signed (`KeyRevoked`). _Expiry:_ a key past its `notAfter` is refused (`KeyExpired`), and so is an index past its own `expiresAt`. `scripts/build-registry.mjs` gives a _changed_ index 365 days and the next sequence; an unchanged one keeps its signature -- **nothing re-signs an unchanged index before it expires** (EXT-23 finding R2: a renewal procedure and an expiry check are release conditions). _Recovery_ from a lost or compromised key is a Yavin release with a new anchor (and the old one revoked); until it is installed, the registry installs no code. A damaged `registry-state.json` is, since EXT-21, refused rather than read as nothing accepted: no code installs until the user resets it. A first install (or a reset) has no record, so an older, still unexpired index can be accepted then (EXT-23 finding R3).

**Trust-anchor delivery.** The production key `yavin-registry-2026-10-19` (Ed25519) was generated on the maintainer's machine; its private half is kept outside the repository (`%USERPROFILE%\.yavin-registry\signing-key.pem`, readable by that user only, unencrypted, with no backup; the script also reads `YAVIN_REGISTRY_SIGNING_KEY`, though no CI uses it -- EXT-23 finding R4) and its public half is the anchor. New anchors reach users only inside a Yavin release, i.e. through Yavin's own update channel -- never through the registry they authenticate. Test builds (the `test-registry` feature only, never shipped) additionally accept `YAVIN_TEST_REGISTRY_KEY`, bound to the loopback `YAVIN_TEST_REGISTRY`, so the end-to-end tests sign their own registry without the production key.

**Enforcement (native).** `marketplace::authenticated_index` fetches and verifies; `stage_package` uses only those bytes for the package's checksum and size. For a pinned registry, anything but `Verified` is refused before any package is downloaded. A registry with no anchor (a custom one) may install declarative packages, but a package with code (`main`) is refused (`RegistryUnverified`) after it is unpacked and before anything is placed. A verified install's signature record is `indexSigned`, naming the registry's base URL, the key id, the package SHA-256 and the anchors' revision; it is bound into the EXT-19 trust record like any other, and `record_matches_source` accepts it only for a copy installed from exactly that base (never a file, never another registry on the same origin). **A verified index adds nothing beyond that:** the package's SHA-256, its files digest and the authenticated trust record are all still required, and a rejected update changes no copy, grant, host, inventory or record. Local packages are never recorded as registry-signed. Open VSX is unchanged (its own pinned package signatures, EXT-09).

**What the user sees.** Above the Yavin registry's listing (not for Open VSX), a notice from the native verification: **Registry index verified** (quiet; its tooltip: signed with the pinned key, published and valid until, "not who wrote them"); **Registry index altered** ("changed after it was signed. Nothing is installed or updated from it."); **Registry not signed**, **Registry key not trusted** ("update Yavin to get the new one"), **Registry key revoked / expired**, **Registry index expired**, **Older registry index**, **Registry index malformed**, **Registry unavailable**; for a registry with no pinned key, a warning that its extensions with code cannot be installed. A refused install or update says why in its alert. An installed copy's Signature row says **Verified registry metadata** -- "…does not verify who wrote it." -- never a verified publisher.

**Threat model.**

| Attacker                                                                          | Protected?                                                                                                                                                          |
| --------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Replaces the index and its checksums (repository, GitHub, network, a cache)       | **Yes**: the signature fails (`SignatureInvalid`), nothing is installed or changed.                                                                                 |
| Serves an older genuine index (downgrade, replay) or two indexes for one sequence | **Yes**, once a newer one was accepted on this machine; and every index expires.                                                                                    |
| Substitutes a package under a genuine index                                       | **Yes**: its SHA-256 and size are the signed index's (`IntegrityFailed`).                                                                                           |
| Holds the registry's signing key                                                  | **No**: they can publish anything. Custody of the key is the boundary; revocation is a Yavin release.                                                               |
| A process running as the same user, or an administrator                           | **No** (unchanged from EXT-19): it can change Yavin's installed files, its anchors in the binary, its state and its records. No privileged service is part of this. |
| Wants a publisher shown as verified                                               | Not offered: the signature authenticates the registry's metadata, not who wrote a package.                                                                          |

**Tests.** `registry_trust_tests.rs`: a signed, fresh index of the registry verifies; a changed byte, a changed signature, no domain prefix, another algorithm, a short signature -- each refused; unknown, revoked and expired keys, another registry's id or base, rotation (old and new keys both pinned; old revoked); expiry, replay, equivocation, the highest accepted kept; duplicate keys, malformed signature files and metadata; the pinned anchors bind the official base, and the published registry verifies under them (changed by one byte, it does not). Through the real installer on a loopback registry: a signed install recorded `indexSigned` across restarts, and its record rewritten to the origin or to another registry on it no longer vouching; **the attack** (index and checksum replaced together, the old signature beside them), no signature, a same-size package swapped, a replay, another pinned key, another registry's id -- each refused with the installed version, its grant, trust and signature records unchanged and still running; an unpinned registry installing no code; offline and interrupted updates changing nothing; a file never index-signed. **Each protection proven:** eleven mutations (signature not checked; any anchor for any base; replays accepted; expired indexes accepted; duplicate keys accepted; the registry id not checked; revoked keys accepted; a failed index installing anyway; unpinned code installed; an index-signed record accepted for a file; one bound by origin only) are each caught. `registryTrust.test.ts`: each status's wording. UI on the mock: every notice. The installed application (`tests/real/marketplace.spec.ts`): a package from a signed index installed and shown "Verified registry metadata"; the index altered after signing, said, and its update refused with the installed version kept and running; every other packaged test now runs against a signed registry.

**Residual risks.** Key custody (the private key on one machine: back it up offline, or move signing to CI or a hardware key); the index must be re-signed before it expires (yearly); a fresh install has no replay floor until its first verified index; the same-user boundary (EXT-19); publisher identity is not verified; custom registries cannot install code until a way of pinning their keys is designed.

### Open VSX compatibility: VS Code extensions' code, languages and grammars (EXT-25)

The audit, the benchmark and every number: [OPEN_VSX_COMPATIBILITY_AUDIT.md](OPEN_VSX_COMPATIBILITY_AUDIT.md). The API inventory: [`src/services/extensions/vscodeApi.json`](src/services/extensions/vscodeApi.json). Benchmark records: [`benchmark/openvsx/`](benchmark/openvsx/). This section supersedes what EXT-03 and EXT-04 say about VS Code extensions' code, languages and grammars.

```text
 .vsix ─ unpack (EXT-02 limits, unchanged) ─ vsix::adapt ─┬ themes, snippets (EXT-04)
                                                          ├ languages, language configuration, TextMate grammars ── window (declarative.ts)
                                                          └ code: browser before main ── manifest main + vsix.runtime
 load: extension_host.rs ── read_vscode_main + read_modules (verified copy) + vsix.runtime ──► host
 host: bootstrap.js + vscode.js ── CommonJS loader, require("vscode"), Node built-ins policy, timers
       every vscode.* call = the extension protocol's requests, checked natively and in the window
```

**The adapter** (`vsix.rs`) keeps what Yavin supports, under ids the extension owns, and lists the rest:

- **Code.** The entry point is `browser` before `main`: a web extension is written for a runtime without Node.js. An ES module does not run, and the adapter says so.
- **Commands, views and view containers.** VS Code ids become `<id>.<slug>-<tag>`; the original ids are kept in `vsix.runtime` for the layer.
- **Settings.** Boolean, number, string and enum settings become Yavin settings. Others keep their defaults, readable by the code.
- **Keybindings.** One chord, a key Yavin binds, and a `when` clause that is absent or an editor focus.
- **Menus.** commandPalette, editor/context, explorer/context and view/title, with Yavin's two `when` conditions.
- **Activation events.** The ones Yavin raises, plus the implicit ones. `workspaceContains` becomes "in every folder".
- **Text.** `%key%` texts resolve from `package.nls.json`.
- **Permissions.** The manifest asks for `documents.read`, `documents.edit`, `editor.control`, `workspace.fs.read` and `secrets`; the user grants each, or not (EXT-07).
- **Size.** The generated manifest stays within Yavin's 64 KiB, shortening descriptions and then leaving out settings, keybindings and menus if it must.

Copies installed before EXT-25 keep the manifest they were installed with, which has no `main`: their code still never runs.

**The compatibility layer** (`crates/ide-plugin-host/src/vscode.js`, inside the bootstrap) runs only for such an extension.

- **Loading.** It loads the package's `.js`, `.cjs` and `.json` files as CommonJS modules. The native side sends them all at load: at most 2000 files and 24 MiB, from the copy the inventory verified (`extensions::read_modules`). _As Node.js since EXT-28:_ one `require.cache` for the extension, keyed by file name (deleting an entry loads the file again); a module whose code throws is not kept, so requiring it again runs it again (before, it returned its half-built exports); circular requires see the exports as they were; `module.parent`, `children`, `require` and `require.main`. An absolute path is found only inside the extension's package, and climbing out of it is `MODULE_NOT_FOUND`. ES modules are still refused (deferred: OPEN_VSX_COMPATIBILITY_AUDIT.md, §D3).
- **`require("vscode")`.** This is the API mapped onto the protocol (`vscodeApi.json`). _Corrected at EXT-26:_ graded by evidence, 5 entries are FULL, 31 PARTIAL, 2 STUB (`window.state`, `onDidChangeWindowState`), 63 NOT VERIFIED (implemented, but no test exercises their behaviour) and 83 UNSUPPORTED. EXT-25's "FULL 24, PARTIAL 77, no stubs" counted members that exist, not members that work. The EXT-26 roadmap is in [OPEN_VSX_COMPATIBILITY_AUDIT.md](OPEN_VSX_COMPATIBILITY_AUDIT.md), Part A. _Corrected again at EXT-27,_ from behavioural tests (Part C there): 21 FULL, 80 PARTIAL, no STUB, no NOT VERIFIED, 83 UNSUPPORTED. Every provided entry has at least one test of what it does; most are PARTIAL because they do a documented subset of VS Code's behaviour. _At EXT-28_ the runtime part was graded again (Part D there): 22 FULL, 88 PARTIAL, 83 UNSUPPORTED, of 193 entries. _At EXT-29_ nine entries moved from UNSUPPORTED to PARTIAL (Part E there): 22 FULL, 97 PARTIAL, 74 UNSUPPORTED.
- **Synchronous reads.** What VS Code gives synchronously (the active editor, documents' text) is fetched before each entry: activation, a command, a provider, an event.
- **Edits.** Editor and workspace edits are `documents.edit` requests. _Fixed at EXT-27:_ the application's window proxy (`workspaces.ts`) did not forward `documents.edit`, so no edit reached a document in the application; `createWindowProxy` (`extensions/window.ts`) now forwards every member, and a test checks each one. The window applies an edit through `extensions/documentEdit.ts`.
- **Window state (EXT-27).** `window.state.focused` is the window's real focus (`services/windowFocus.ts`): in the application, whether Windows has the window as its foreground window, not minimized (`src-tauri/src/window_focus.rs`: the `window_focused` command, and `yavin://window-focus` events from WinEvent hooks on the UI thread for foreground and minimize changes); in a browser window, the DOM's focus and blur. Measured in the packaged application, neither the DOM nor Tauri's focus API follows the OS: `document.hasFocus()` stays true when another application takes the foreground or the window is minimized; Tauri's focus events follow WebView2's keyboard focus, and `is_focused` answered false while the window was in front. The host sends `window.state` events on a change only, and answers a `window.state` request; neither needs a permission. `active` is the same as `focused`: Yavin does not track recent interaction. In a window that does not report its focus, reading `window.state` is an `UnsupportedApi`.
- **Startup activation (fixed at EXT-27).** An extension installed or enabled after the window started still activates on `onStartupFinished` (or `*`) and on the folder opening, as in VS Code, once per registry entry and never while extensions are held (`manager.ts`). Before, it waited for the next window.
- **Unsupported APIs.** Anything not provided fails with `UnsupportedApi: <api> is not supported by Yavin`, logged once. The host records it per extension, and the extension's page lists it.
- **Node.js built-ins.** Pure ones are provided: path, events, util, assert, url (EXT-28: `URL`, `URLSearchParams`, and file URLs with Node.js's Windows rules), crypto's random part (EXT-28), Buffer, os (platform only), http status codes, tty, console, `perf_hooks.performance`. Any other built-in loads, but its members fail when used. `process.env` is empty.
- **Runtime globals (EXT-28).** What QuickJS lacks and VS Code extensions use, installed only where the engine has none:
  - `URL` and `URLSearchParams` (the WHATWG URL Standard), in `ide-plugin-host/src/web.js`;
  - `crypto.getRandomValues` and `randomUUID`;
  - `EventTarget`, `Event`, `AbortController` and `AbortSignal`;
  - `structuredClone`;
  - a `navigator` that says it is Yavin's host on Windows;
  - and, in `intl.js`, the part of `Intl` the benchmark's extensions use: `Collator` (also behind `localeCompare`), `Segmenter` by graphemes, `ListFormat` and `DateTimeFormat`, in English. The rest of `Intl` fails with `UnsupportedApi`.

  The host inserts both files before `vscode.js`. Their behaviour is checked against Node.js's own answers (`tests/runtime.rs`, with vectors from `scripts/runtime-vectors.mjs`).

- **Random values (EXT-28).** The host has one more native function, `__yavin_random(n)`: at most 65,536 bytes from the operating system (`getrandom`; ProcessPrng, which an AppContainer allows). The bootstrap captures it and removes it from `globalThis` before any extension code runs. `Math.random` is never a source.
- **Unhandled promise rejections (EXT-28).** They are said in the extension's log once an entry's jobs have run, as Node.js says them, at most ten per entry (`runtime.rs`, QuickJS's rejection tracker). Before, they were lost.
- **Core API (EXT-29).** Pickers, file watchers, save and selection events, formatting and code-action providers, and diagnostics in the Problems view. Each goes through the protocol and both permission checks (`extension_permissions.rs`, `permissions.ts`, the shared `permissions.cases.json`; 30 bridge methods). Nothing gives an extension a file system or a process.
  - **Prompts.** `showQuickPick` and `showInputBox` are `window.quickPick` / `window.inputBox` requests with an id the extension owns (`<id>#prompt#n`, checked by both sides). The window shows them in Yavin's dialog style, naming the extension (`components/extensions/ExtensionPrompt.tsx`, queued by `extensions/prompts.ts`, at most 8 waiting). `host.ts` keeps an `AbortController` per prompt: an extension's new prompt replaces its open one, and `window.cancelPrompt`, a stop, a crash, a disable and the window closing all answer the prompt with null. A cancelled token settles the extension's promise at once and tells the window to close the prompt; a late answer is dropped. `validateInput` is asked back (`prompt.validate`, the extension's own boxes only, 150 ms after typing stops and again on accept; an error blocks accepting).
  - **File watchers.** The native watcher's `resource-changes` batches (`App.tsx`) reach the host through `ExtensionWindow.files`. `host.ts` keeps only paths inside the workspace, turns a rename from outside into a create, and sends `files.change` events of at most 500 changes, to extensions that follow it and hold `workspace.fs.read`. The layer matches each watcher's glob or `RelativePattern`, honours its ignore flags, and delivers a rename as a delete, then a create.
  - **Save and selection events.** `documents.save` (after a save) and `editor.selection` (the active editor's selections, from `cursorStatus`) need `documents.read`. Before a save, `DocumentService.save` awaits one hook (`setBeforeSave`; it does not re-enter for the same document). In the application the hook asks the host's `willSave`: each active extension that follows `documents.willSave`, within one shared 1.5 s budget per save. Its `waitUntil` edits are applied through `DocumentService` (undoable, the document stays dirty) only with `documents.edit`; without it, the edits are refused and logged. A failing hook never stops the save.
  - **Formatting and code actions.** They are provider kinds (`formatting`, `rangeFormatting`, `codeActions`) on `provider.invoke`, with a 5 s limit for formatting. When Yavin stops waiting, it sends `provider.cancel` and the provider's token is cancelled. `editor/extensionMonaco.ts` applies edits only to the model version they were asked for, and refuses out-of-range or overlapping edits. A code action's edits are kept only for the document asked about; one that edits other files is shown disabled. Its command runs in the extension (`codeAction.run`, offered handles only) through one Monaco command, `yavin.extensions.codeAction`.
  - **Diagnostics.** `createDiagnosticCollection` sends batched `diagnostics.set` requests (200 files each) and `diagnostics.clear`, for a collection the extension owns (`<id>#diagnostics#n`). `host.ts` validates each file (inside the workspace; untitled documents skipped), range, severity, code, tags and related places. It publishes them to the Problems store (`panel/problems.ts`, which also gives the editor its markers), as owner `ext:<generation>:<collection>:<resource>`. An extension clears only its own problems, and all of them when it stops. Before EXT-29, diagnostics were editor decorations.
- **Webview panels (EXT-31).** `window.createWebviewPanel` shows an extension's HTML in a tab of Yavin's editor area, inside `<iframe sandbox="allow-scripts">` (`components/extensions/ExtensionWebview.tsx`), never as Yavin's markup. Five owned requests (`webview.create`, `update`, `postMessage`, `reveal`, `dispose`, id `<id>#webview#n`; 35 bridge methods) and three events to the owner only (`webview.message`, `webview.viewState`, `webview.disposed`). Its isolation is native (`src-tauri/src/extension_webviews.rs`; the reasons are in its module documentation and the audit, Part G):
  - **Origin.** Pages are `https://yavin-webview.invalid/<token>/index.html`, answered by Yavin's own WebView2 `WebResourceRequested` handler, not a Tauri custom protocol (which Tauri treats as a local origin, allowed application commands). WebView2 adds Tauri's IPC script to every frame; from this origin it reaches nothing (the packaged test: `invoke` never answers and has no effect, `ipc.localhost` is refused).
  - **Policy.** Every page carries a CSP header: no network (`connect-src 'none'`), scripts (only with `enableScripts`), styles, images, fonts and media from the webview origin (and `data:`/`blob:` for media), no frames, objects, forms or `<base>`. The window's own CSP has `frame-src https://yavin-webview.invalid`.
  - **Navigation.** `FrameNavigationStarting` cancels every frame navigation that is not to a live panel's page. WebView2 then shows its own error page in the frame; the window pings the frame after each load, and a frame that does not answer within 1 s is served its page again, with its saved state (at most 3 times a minute). Its "ready" names its revision (`?v=`), and is taken only from the page the frame was last given: WebView2 can drop a frame navigation that closely follows another, and a page not ready within 3 s of being given is given again, within the same bound.
  - **Ownership and files.** A panel's token (32 hex digits from the OS's random source, made in the layer) is bound once to the window and the extension. Files (`/<token>/res/<path>`) come only from that extension's verified copy, inside its `localResourceRoots` (canonical paths, no links, at most 16 MiB, read on the UI thread); roots outside the copy load nothing.
  - **The page's API** (`src-tauri/src/webview_bootstrap.js`, inserted before the extension's own `<head>` content): `acquireVsCodeApi()` once (postMessage, getState, setState), VS Code's theme variables and body classes in Yavin's colours, links that do not navigate.
  - **Bounds** (`services/extensions/webviews.ts`): messages 1 MiB of JSON each way, 500 a second from a frame, 64 queued until the page is ready; state 256 KiB (written natively at most every 200 ms); 16 panels an extension, 32 a window, 8 kept alive while hidden.
  - **Lifetime.** A panel is disposed when its tab closes, and with its extension's stop, disable, crash or uninstall, a workspace switch, a reload of the window (`on_page_load`) and the window's closing. Panels are not restored after a reload (no serializer).
- **Workers and language clients (EXT-32).** `new Worker(url)` in a VS Code extension's code runs a QuickJS runtime of its own in the host (`crates/ide-plugin-host/src/worker.rs`, its scope `worker.js`; the reasons are in its module documentation and the audit, Part H). Web extensions' language servers run there, Red Hat YAML's among them, and speak LSP to the extension's own client. Yavin sees only the extension's providers and diagnostics, as from any extension: no parallel language service, and no process.
  - **Isolation.** The worker speaks only to its extension (`postMessage`, JSON values). It has no requests, events, files, network, `importScripts`, nested workers, `require` or `process`. Its script is a JavaScript file of its package, already loaded with the extension's code. The host's functions are removed before its script runs.
  - **Ownership.** Workers live in their extension's `ExtensionRuntime` and are dropped with it: unload (stop, disable, uninstall, crash) and the host's end (workspace switch, window close). Ids are the extension's own.
  - **Bounds.** 4 workers an extension and 16 a host; 4 MiB of JSON a message and 1000 waiting each way; a 16 MiB script; the host's memory limit and deadlines on every entry, a worker past its deadline ended and its extension told. Each entry is one step of the host's loop (`ExtensionRuntime::pump_step`), at most 256 steps or 50 ms a turn, so a worker shares the host and does not hold it.
  - **Finding files (EXT-33 E0).** `workspace.findFiles` asks `fs.findFiles` (`workspace.fs.read`, its own id, `fs.cancelFind` on its token), answered by Yavin's own search (`search_project` listing files: the bundled ripgrep, fixed arguments, the open workspace only, `.git` never, at most 10 000). Globs that are absolute, hold `..`, begin with `-` or `!`, or hold NUL or a line break are refused in the window before any search; results are canonical workspace URIs (as documents are spelled), anything outside dropped. Not a process for the extension, and no new file access.
  - **The layer, for language clients.**
    - `window.tabGroups` gives one group of the open documents' text tabs.
    - `workspace.registerTextDocumentContentProvider` gives the extension's own scheme's documents, read by its own `openTextDocument`.
    - `ExtensionContext.globalStorageUri`, `storageUri` and `logUri` are addresses of a scheme nothing reads or writes (`yavin-storage:`): still no folder of its own.
    - Providers of what the editor does not show (code lenses, folding, links, colours, inlay hints, semantic tokens, …) are registered inert and said once.
    - Completion, hover, definition, references and symbols get the cancellation token the window cancels when it stops waiting, as formatting did since EXT-29.

**New in the extension API (2.1.0, additive)**:

| Addition                                                                | Where                                                                                             | Bounds                                                                                                                                               |
| ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| `setTimeout`, `setInterval`, `setImmediate`, `clear*`                   | `runtime.rs` keeps them; each fires as an entry under the call deadline and the watchdog          | At most 1000 waiting, intervals of at least 10 ms                                                                                                    |
| `documents.edit` (capability `documents.edit`, granted by the user)     | `host.ts` → `ExtensionWindow.documents.edit` → `DocumentService.edit`                             | Open documents only; one unsaved, undoable change; refused on a stale version, a proposal or a read-only document; at most 1000 edits, 1 MiB of text |
| `statusBar.set` / `statusBar.remove` (mandatory, owned `<id>#status#n`) | `host.ts` → `StatusBarStore` → `StatusBar.tsx`; a click asks the extension (`statusBar.activate`) | 20 per extension, 100 characters, plain text in Yavin's style, the tooltip names the extension                                                       |
| A `load` of up to 32 MiB (`protocol.rs`)                                | Only a load: every other message is still at most 1 MiB                                           | —                                                                                                                                                    |

**The host's stack** (fixed by EXT-25): extensions run on a thread with a 32 MiB stack, with QuickJS limited to 8 MiB. Deep recursion is a `RangeError`. Before, it overflowed the native stack and ended the host, because QuickJS's default limit is a Windows main thread's whole stack.

**Languages and grammars in the window.**

- **Associations.** `services/language.ts` adds contributed file extensions and names for files Yavin does not know itself; Yavin's own languages are never re-labelled.
- **Monaco languages.** `editor/declarativeMonaco.ts` registers a Monaco language for each contributed language that Yavin has no tokenizer of its own for (unknown ones, and the INI stand-ins for TOML and similar), and sets its configuration (`languageConfiguration.ts`; patterns with nested unbounded repetition are refused).
- **Grammars.** A grammar becomes semantic tokens from a Web Worker (`editor/textmate.worker.ts`, `services/extensions/textmate.ts`). The engine is `@shikijs/vscode-textmate` with Shiki's JavaScript regular-expression engine, because the CSP allows no WebAssembly. The worker is ended after 4 s; budgets are 50 ms a line and 1.5 s a document. Tokens use the theme scope table, so extension themes colour grammar tokens.
- **Not applied.** Injection grammars.

**Compatibility UX.**

- An Open VSX listing is "Not verified" until installed (`marketplace/versions.ts`); its categories no longer refuse it.
- An installed extension's page shows the verdict, the installed parts, the activation state and the APIs it used that Yavin lacks (`vscodeCompatibility.ts`).
- `engines.vscode` is shown and never enforced: Yavin implements APIs, not a VS Code version.

**Install path fix.** Open VSX's file host serves many checksums as `application/octet-stream`. Those packages could not be installed; now a checksum is accepted as text or an octet stream and then checked strictly (`Kind::Checksum`).

**Not supported, and not claimed.**

- Custom editors, webview views (`registerWebviewViewProvider`) and webview serializers; tree views (EXT-31 provides webview panels; no benchmark extension was found blocked by tree views, see the audit, Part G).
- Source control, testing, debug, tasks, notebooks, authentication and terminals.
- Language servers started by extensions as processes: extensions cannot start processes. The threat model and design for a brokered process capability are in [PROCESS_CAPABILITY_DESIGN.md](PROCESS_CAPABILITY_DESIGN.md) (EXT-33); nothing of it is implemented, pending approval. Since EXT-32 a server in a Web Worker runs (H2 of the audit's Part H), but not one that needs WebAssembly or the network.
- `createQuickPick` and `createInputBox`, `languages.getDiagnostics` and `onDidChangeDiagnostics`, file-operation events (EXT-29 provides the simple pickers, file watchers, save events, formatting and code actions).
- ES modules, native modules and Node.js's system modules.
- Product icon themes; file icon themes drawn with a font or PNG (EXT-30 shows file icon themes' SVG icons).

A Node.js extension worker was investigated and not introduced; the reasons are in the audit, §5.

### Release hardening and production readiness (EXT-24)

What changed, as verified (the evidence, every issue and its status: [EXTENSION_RELEASE_AUDIT.md](EXTENSION_RELEASE_AUDIT.md), EXT-24; the signing procedures: [REGISTRY_KEY_MANAGEMENT.md](REGISTRY_KEY_MANAGEMENT.md)).

**Version.** One source: `src-tauri/tauri.conf.json`'s `version` (the installer's); Vite gives it to the window as `__YAVIN_VERSION__` (`src/appVersion.ts`), so nothing else spells it. `scripts/release-version.mjs` (CI on every push; `--release=<tag>` on a release tag) fails a version that is not `MAJOR.MINOR.PATCH` within Windows Installer's limits, is below a released one, was released already, or is written out in the window's code; and a production configuration that opens a remote debugging port, enables `test-registry` by default or changes the identifier.

**Installer policy** (measured with real packages). The production UpgradeCode is pinned (`7150e972-3adc-597c-95e0-96663d30edba`, the one 2.1.0 used); test builds (`tauri.e2e.conf.json`) have their own, so a test package -- which accepts a registry key from its environment -- can never replace a real Yavin. A newer version upgrades in place, keeping the user's data (it is never in the install folder). A package built since EXT-21 refuses to install over a newer Yavin. Two packages of one version replace each other (Windows Installer's same-version upgrade): a version is never released twice. **Limits:** a package built before EXT-21 downgrades any Yavin, and nothing later can stop it -- none was ever published, and none may be; an upgrade killed mid-copy leaves no Yavin registered until the installer runs again (data intact).

**Platforms.** Windows x64 only for executable extensions (AppContainer and Job Object); elsewhere the host refuses to start and themes and snippets still apply.

**Registry signing and deployment.** The index is built and signed by `scripts/build-registry.mjs` (`--renew` re-signs unchanged content with the next sequence and new dates); its registry id and key id are the anchors', the key must be active, and each signature is verified under the pinned key over the exact bytes before anything is written. It is deployed by pushing `registry/` to `main` (served by GitHub at the pinned base). `scripts/verify-registry.mjs` verifies what is **deployed** -- the signature over the bytes served, the key's status and dates, the registry id, the floor, expiry with a 90-day warning, and (daily) that the deployed bytes are the repository's; `--files` verifies a candidate before publication. CI's `registry` job runs both daily. Signing in CI is prepared (`registry-sign.yml`: a protected environment, manual runs, an artifact for review, never pull requests) but inactive: the key is not yet in custody (EXT-24 R4).

**Freshness floor.** Each pinned registry has a required `minSequence`: an index below it is a replay on every device -- a first install, a reinstall, a reset or lost record of accepted indexes -- whatever the registry serves. Each release raises it to the published sequence; a release can therefore never accept an index older than it shipped with, while a device's own record (EXT-20) still protects it beyond that.

**CI.** Independent jobs -- version, typescript, ui, rust (fmt, clippy and tests, default and `test-registry`), registry -- plus, on release tags and manual runs, the security mutation proofs (`scripts/security-mutations.mjs`, 203) and the packaged-installer jobs (`e2e-installer` and `installer`, which test the MSI of this version, just built). `release-gate` fails unless every job required for the run passed (skipped counts as failed). No job holds a signing secret. It runs on GitHub now, on every push and pull request, and on a daily schedule; what has never passed there is the release-tag run, which fails at the packaged jobs (REL-6).

**Also fixed.** A lazily loaded editor no longer takes focus over a move the user made since opening the file (`src/services/focusIntent.ts`); the terminal tests identify processes by PID and start time (a reused PID had named system services as the shell's children); the packaged harness resolves 8.3 paths.

### Final security and release readiness (EXT-23)

**Scope and date.** EXT-01 … EXT-22, audited on 2026-10-19 at commit `8bd7173` plus EXT-23's regression tests, against the code, the tests, the packaged application, the deployed registry and real installer packages. The requirement → enforcement → test matrix, the installer experiment and the blockers in full are in [EXTENSION_RELEASE_AUDIT.md](EXTENSION_RELEASE_AUDIT.md).

**Results (EXT-23 runs; EXT-22 baseline in brackets).**

| Suite                                              | Result                                                                                                                                                                                                                                   |
| -------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Rust: fmt, clippy (default and `test-registry`)    | clean                                                                                                                                                                                                                                    |
| Rust workspace, default                            | 863 passed, 0 failed, 25 ignored [861]. One earlier run: `terminal::killing_a_terminal_ends_its_shells_children_and_grandchildren_by_pid` failed once in five runs (passes alone, three times); terminal, not extensions; load-sensitive |
| Rust workspace, `--features test-registry`         | 863 passed, 0 failed, 25 ignored                                                                                                                                                                                                         |
| Network (`live_*`, ignored by default)             | 4/4: the **deployed** registry verifies under the pinned key and every package stages; Open VSX signatures under its pinned key                                                                                                          |
| Mutation proofs (re-run, drifted ones re-targeted) | 103 mutations in 11 suites, every one re-run (10 whose code had moved re-targeted, 2 retried after Smart App Control blocked them): 102 caught; EXT-12 D11 not caught by design (`semver` refuses `                                      |     | ` first). EXT-09 M9 and EXT-17 M5 were caught only once EXT-23's two new tests existed. Sources byte-identical afterwards | \|` first); EXT-09 M9 and EXT-17 M5 were **not caught** until EXT-23's two new tests (both now caught). Sources byte-identical afterwards |
| TypeScript: tests, typecheck, prettier             | 1004 passed, 0 failed [1004]                                                                                                                                                                                                             |
| Packaged MSI                                       | 17/17 [17/17]                                                                                                                                                                                                                            |
| Mock UI                                            | 467 passed, 5 failed [469, 3]; alone 4 of the 5 pass; `explorer-migration:613` fails at HEAD too (2 of 3, EXT-20). No window code changed in EXT-23                                                                                      |
| CI on GitHub (`8bd7173`)                           | **failed at `npm run test:ui`** (later steps skipped); the test is NOT VERIFIED (logs need authentication). The same step failed on `e29467e` and `dc5e94f` and passed on the next commits                                               |

**Defects found and fixed.** Two missing regression tests for real protections: a listed signature record not bound to the copy's package (the page could say "Verified registry metadata" for bytes it never matched; code was already refused by the trust record) -- `a_listed_signature_record_must_be_the_copys_own`; and the refusal to rebuild over newer inventories an older Yavin set aside (removing it would have rebuilt over the user's data, unnoticed by any test) -- `ext23_newer_inventories_an_older_yavin_set_aside_are_never_rebuilt_over`. Three documentation claims were wrong and are corrected: the registry is _not_ re-signed yearly; an unreadable replay record is refused (EXT-21), not read as empty; `allowDowngrades` does not stop old packages or same-version builds. No enforcement code changed.

**Platforms.** Windows (x64) is the only platform where executable extensions run: the host is spawned in an AppContainer inside a Job Object; elsewhere `sandbox::spawn` refuses and no extension code runs, while themes and snippets still apply. Extension secrets need Windows Credential Manager; without it they fail closed. Trust records need DPAPI; without it no code runs.

**Threat model.** In scope and enforced natively: tampered or substituted packages and indexes, replay of an older index on a device that accepted a newer one, offline and cross-account edits of the extensions folder, extensions exceeding their grants, sandbox escape attempts by extension code, malformed and adversarial inputs. Out of scope: a process running as the same user, an administrator, and anyone holding the registry signing key. Not established: publisher identity -- an Open VSX signature proves open-vsx.org published the bytes, a Yavin index signature that the holder of Yavin's key listed them; neither says who wrote them.

**Registry and signing.** Deployed `index.json`/`.sig` are byte-identical to the repository; sequence 1; issued 2026-10-19; expires **2027-10-19**; key `yavin-registry-2026-10-19` (`notAfter` 2028-10-19). The private key is an **unencrypted** file on one developer machine, readable only by that user, never in the repository or its history, with no backup, CI secret, hardware key or rehearsed rotation. Nothing renews the index before it expires, and CI never checks the registry.

**Installer and old builds.** Measured with five real packages: same-version builds replace each other silently; a new-style package refuses to downgrade; an old-style package (every build before EXT-21) downgrades freely. No installer was ever published (0 releases, 0 tags).

**Release checklist.**

| Item                                                                                                   | Status        | Evidence / condition                                                                                                                                |
| ------------------------------------------------------------------------------------------------------ | ------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| Native enforcement of packages, index, trust, permissions, secrets, sandbox, dependencies, diagnostics | PASS          | Matrix rows 1–10, 13; mutation proofs                                                                                                               |
| UI says only what the native side decided; no publisher identity claimed                               | PASS          | EXT-20/22 tests; EXT-22 audit of the installed app                                                                                                  |
| Deployed index verifies under the pinned key                                                           | PASS          | `live_official_registry_index_and_packages`                                                                                                         |
| Application version strictly increasing; installer downgrade refusal verified with real packages       | PASS (2.2.1)  | Published 2.1.0 then 2.2.1, each above every earlier build; a new-style package refuses to downgrade (EXT-23 experiment). Raise it on every release |
| Never publish EXT-13 … EXT-20 (or older) builds                                                        | PASS (so far) | Two releases, 2.1.0 and 2.2.1, both after EXT-20; a policy, not enforceable by code (R7)                                                            |
| Signing key in secure custody, backed up, with a recovery plan                                         | **FAIL**      | Unencrypted file on one machine, no backup (R4); custody beyond this machine NOT VERIFIED                                                           |
| Index renewal before expiry, and expiry monitored                                                      | **FAIL**      | Not implemented (R2); due before 2027-10-19                                                                                                         |
| First-install replay policy                                                                            | PARTIAL       | Nothing older to replay yet; a release-pinned minimum sequence is needed before sequence 2 (R3)                                                     |
| Same-user malware stated as excluded                                                                   | PASS          | This section; EXT-19                                                                                                                                |
| CI green on the release commit                                                                         | PARTIAL       | On 2.2.1's commit the push run passed and the daily runs pass; the release-tag run failed at the packaged jobs, which build no signed MSI (REL-6)   |
| Packaged and network tests in CI                                                                       | NOT VERIFIED  | Run locally only; CI builds no MSI                                                                                                                  |

**Recommendation: NO-GO** for a public release of the extension system as it stands. The native security model is sound and proven -- every protection tested, mutation-proofed and checked in the installed application -- so this is not a design problem. But release conditions fail that cannot be closed in code: (1) a strictly increasing application version on every release, with downgrade refusal re-checked on the real packages -- met by 2.1.0 and 2.2.1, and a standing requirement for each one after; (2) the registry signing key moved into secure custody with an encrypted offline backup and a written rotation and recovery procedure, confirmed by its owner; (3) a reviewed renewal procedure and an expiry check for the signed index; (4) CI green on the release commit, which now means the release-tag run's packaged jobs, since they are what fails there (REL-6, REL-7). With those met and verified, the recommendation becomes **GO**, with the first-install replay floor (R3) required before the index's second sequence is published.

**Launch decision (2026-10-19).** The release owner launched **2.1.0** as the first build with the NO-GO items accepted: the version condition is met; key custody (R4), index renewal (R2) and CI remain open and are listed as known limitations in [RELEASE_NOTES.md](RELEASE_NOTES.md).

### Extension UX and integration (EXT-22)

**How it was audited.** Every journey was walked in the installed application (the release MSI, real registry, real native installer and host), a screenshot and an accessibility snapshot taken at each step: browsing, an extension's page and its tabs, installing with the permission review, permissions revoked, disable and enable, the host restarted, an update while running, the registry's index altered, legacy copies, uninstall, and a newer inventory.

**What was wrong, and what changed.**

| Defect (seen in the running app)                                                                                                                                               | Now                                                                                                                                                                                                                                                                                                                                   |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| An installed copy's **Source** was the marketplace being browsed, not where the copy came from; its package digest was shown nowhere.                                          | The native listing reports each copy's **provenance** from the inventory (`Provenance`: registry, Open VSX, file or unknown; the registry's address; the package SHA-256), for the copy actually in use (a fallback's own). The page shows _Installed from_ and _Package SHA-256_, and says whether the files are checked against it. |
| With the registry's index **altered**, the view still showed **Update Available** and an Update button (and the badge), from the index that failed.                            | An update from a registry whose index failed (or that is unreachable, or has no trusted key, for code) is **Update Blocked** -- a notice beside the status, never the status -- with no Update button, menu item, page button or version install, and no badge. The native side refuses on its own; the view no longer offers it.     |
| A refusal of the registry's **index** was said as the package's signature ("…signature does not match the package"); EXT-20/21 refusals had no words ("something went wrong"). | Index refusals are said as such ("The registry's index was changed after it was signed…"); every EXT-20/21 code (unverified, wrong registry, expired, replay, malformed, replay record, inventory) has its own message. Package-signature messages (EXT-09) are unchanged.                                                            |
| A view of a copy refused for its files read **"Activation failed: IntegrityUnverified: …"**; the card had no way out.                                                          | The view says _Not running: …_ with the reason and where to act; a copy whose code may not run has **Reinstall** on its card.                                                                                                                                                                                                         |
| An extension's page stated a refused copy **twice, under two labels** (_Reinstall Required — …_ and a _Not Checked_ note repeating it, "Its code does not run" twice).         | The header names the status; the note below explains it once, under the same label, with its action. The _Installed files_ row keeps the fact about the files (Not Checked, Not Verified).                                                                                                                                            |
| With the inventory **unusable**, the view said "No extensions installed yet" and offered Install buttons the native side refuses; the reason repeated the explanation.         | The view says the installed extensions are not shown and nothing can be installed until the inventory can be used, and offers no install; the native reason is under _Details_.                                                                                                                                                       |

**The status model.** Each fact is said once, in its place: the runtime status (Active, Activating, Enabled, Failed, Disabled…) is the status; security that stops code (Reinstall Required, Not Verified) replaces it -- never shown as merely stopped or as an update; update availability (Update Available, Update Blocked), a permission Yavin refused, files never checked and a fallback in use are notices beside it; the inventory and the registry's verification are notes above the list. A running extension stays Active whatever is said beside it.

**Not changed (recorded).** The installed card shows the publisher as the id's prefix (`yavin`), the page the registry's display name (`Yavin`): the card has no registry record to hand without a fetch per card. Neither is a verified identity.

**Tests.** `marketplace.test.ts` (`EXT-22 *`): a blocked update is never the status, a running extension stays Active, verified offers it again; what each registry state refuses; index refusals and every EXT-20/21 code worded; a refused copy's view. `extensions.test.ts`: provenance reaches the registered copy and follows it. `extension_upgrade_tests.rs` (`ext22_*`) and `registry_trust_tests.rs`: the listing's provenance for file and registry installs, a fallback's own, nothing for a rebuilt copy. UI on the mock: provenance; a blocked update (no button, no badge) and offered again once verified; Reinstall on the card; a paused inventory offering nothing. Earlier tests that asserted the duplicated statement now assert it said once. The installed application: provenance and digest; an altered index's update blocked; a legacy copy's view and its card's Reinstall.

### Release checklist (carried forward at EXT-22)

None of these is resolved; each must be checked for every release.

- **Application version.** Every release needs a strictly increasing application version (`tauri.conf.json`, still `2.0.0` for every build so far); `allowDowngrades: false` compares it, so verify the installer refuses an older package over a newer one with two real packages.
- **First-install registry replay protection** is unresolved: a fresh install has no record of accepted indexes until its first verified one (EXT-20).
- **EXT-13 … EXT-20 builds** keep their old downgrade behaviour (EXT-21) and must not be re-shipped.
- **Same-user malware** is outside the threat model (EXT-19): a process running as the user can rewrite Yavin's files, records and anchors.
- **Registry signatures do not establish publisher identity** (EXT-09, EXT-20), and nothing may present them as if they did.
- **The production registry signing key** (`yavin-registry-2026-10-19`) needs secure custody and a recovery plan: today it is on one machine; back it up offline, or move signing to CI or a hardware key; recovery from its loss is a release with a new anchor (EXT-20). The index must be re-signed before it expires (yearly).

### Safe upgrade, downgrade and recovery (EXT-21)

**What older Yavins actually do** with an inventory they cannot read -- reproduced by building each and running it against a newer inventory (a test in a scratch worktree of the shipped commit, not in the repository):

| Older build                     | Newer inventory                         | What it did                                                                                                                                                  |
| ------------------------------- | --------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| EXT-13/14 (`1a3265b`, schema 1) | version 3 or 4                          | 1st start: `inventory.json` moved to `.v3-<ms>.bak`; 2nd: its last-good copy too; **3rd: rebuilt** -- every extension disabled, grants gone, source unknown. |
| EXT-19 (`dc5e94f`, schema 3)    | EXT-20's (version 3 with `indexSigned`) | **1st start: both taken for damage** (`.corrupt-<ms>.bak`) **and rebuilt over.** EXT-20 had added a persisted value without bumping the version.             |
| EXT-17 … EXT-20 (schema 2/3)    | a higher version                        | `inventory.json` moved to `.v<N>-<ms>.bak`, refused on every start, nothing rebuilt (EXT-17's guard).                                                        |

In every case the originals survive only as `.bak` files, which those builds prune (the newest 5, and any younger than 30 days, are kept).

**Policy (this build and later).**

- **A newer inventory is left in place** -- never moved, rewritten, migrated down or rebuilt over. Every start refuses it (`InventoryUnsupported`: which version, that it was left exactly as it is, that nothing needs deleting, to install the Yavin that wrote it), and no extension's code runs, no secret is read, nothing can be enabled, granted, installed or removed. When the newer Yavin is back, it finds the inventory as it left it.
- **Readable JSON of a known version that this Yavin cannot read** (an unknown value: what EXT-19 met) is not damage: with a last good copy that reads, that copy is used and the unreadable file kept byte for byte (`.unreadable-<ms>.bak`); without one, both are refused in place -- **never rebuilt over**. Only what is not an inventory at all (not JSON, no readable version) is damage, recovered as before.
- **Version 4** adds no field: it marks EXT-20's `indexSigned`, so EXT-19/EXT-20 builds refuse an EXT-21 inventory as newer (their EXT-17 guard: no rebuild) instead of taking it for damage. **The pin test now covers persisted values** (signature statuses, unchecked reasons, operation states, the trust record schema) as well as fields, each list checked complete by a `match`, so a new value cannot ship without a version bump.
- **Recovering what older Yavins set aside.** Inventories named as those builds name them (`inventory.json.v<N>-<ms>.bak`, `.corrupt-<ms>.bak`, and the last-good copy's) that this Yavin reads are found, read only. With no usable inventory or last good copy, the newest is restored automatically -- before any rebuild. With an inventory in use (an older Yavin's rebuild), the newest one that differs is **offered, never applied**: _Restore_ (the inventory in use is kept first as `.replaced-<ms>.bak`; the set-aside file becomes `.restored.bak`) or _Keep current_ (`.dismissed.bak`). Only a file of exactly that form, directly in the extensions folder, can be restored.
- **Starting over** is offered only while this Yavin cannot use the inventory, after a warning: both files are renamed byte for byte (`.v<N>-<ms>.bak`, where the newer Yavin's recovery finds them) and an inventory is rebuilt from the installed copies -- disabled, no permissions, no code until reinstalled.
- **Recovering data never authorizes code.** A restored or migrated inventory is used as it is: every copy is still checked against its own files digest and authenticated trust record (EXT-19), a fallback on its own; a lost trust key still fails closed. No migration, restore or rebuild makes a files digest, trust record, signature record or grant.
- **Migrations** are deterministic (`parse_inventory`, one place) and recoverable: the original is kept, then both files are written (last good first) atomically (`write_durably`); interrupted anywhere, the next start does the same again. Profiles, settings, grants, package and files digests, trust and signature records, recovery notes and previous copies are kept across versions 1 → 4 (tested from each).
- **Registry replay state** (`registry-state.json`, EXT-20) is never touched by any of this. An unreadable one is no longer read as "nothing accepted" -- that let an older index in, and the next write erased the record: it is left as it is, the index is shown as **Registry replay record unreadable** (`RegistryStateInvalid`), and code is not installed from a signed registry until the user resets it (kept as `.reset-<ms>.bak`). Its format is frozen -- EXT-20 reads and writes it as it is, so a rollback to EXT-20 keeps it -- and a change of format needs a new file. Production signing keys and their storage are unchanged.
- **Secrets** are in Windows Credential Manager under names made from the extensions folder and the owning extension id; nothing here reads, moves or deletes them, so a restored inventory's extensions find theirs (tested). Executable extensions and secrets remain Windows-only.
- **Installer:** `bundle.windows.allowDowngrades: false` -- a package built with it refuses to install over a newer Yavin. Measured with real packages (EXT-23): the check belongs to the _incoming_ package, so every build before EXT-21 (`AllowDowngrades="yes"`) still downgrades freely; and same-version installs count as upgrades, so with every build at `2.0.0` any old build replaces the current one. It protects only once releases carry a strictly increasing version and only new-style packages are published (release gate).

**What the user sees** (the Extensions view, above everything else): **Extensions paused: their inventory is from a newer Yavin** (or **…cannot be read by this Yavin**) with the native reason, what was kept, what to do, _Retry_ and _Start over…_ (a warning, then _Set aside and start over_ / _Cancel_); **Extensions could not be loaded** with the reason and _Retry_; **An older Yavin set your extensions aside** -- when, how many extensions, grants and profiles, that restoring verifies them all again -- with _Restore_ and _Keep current_; a quiet confirmation afterwards. Before EXT-21 a listing that failed at start left the view silently empty. Reinstall Required, Not Verified and Using Previous Version (EXT-17/19) are unchanged.

**Is the older-build downgrade genuinely safe?** **From this build on, yes** for the inventory: tested against this build, nothing an older inventory-aware build sees is destroyed, and what the shipped builds set aside is found and offered back. **For builds already shipped, no, and it cannot be made so**: EXT-13/14 rebuild over a newer inventory on their third start, and EXT-19 over an EXT-20 inventory at once. The data is not lost -- it is in their `.bak` files, which this build recovers -- unless they pruned it (repeatedly damaged, older than 30 days), and anything done in the older build after its rebuild is replaced by a restore (the replaced inventory is kept). Running an older build also never runs code the newer one would refuse (EXT-19's records still bind it), but it does run under the older build's own, weaker rules.

**Release gate.** Bump the application version every release (else `allowDowngrades` does nothing); never re-ship EXT-13…EXT-20 builds; replay protection on a first install (no floor until the first verified index) remains open, as recorded at EXT-20.

**Tests.** `extension_upgrade_tests.rs` (`ext21_*`, through the service with restarts): a newer inventory refused in place on every start, nothing in the folder changed, nothing allowed; an unreadable one never rebuilt over, and recovered from its last good copy; migration from versions 1, 2, 3 and 4 keeping everything (and EXT-20's `indexSigned` under version 3), idempotent; interrupted migrations; damaged inventories with a good backup, with only a set-aside one, and with nothing (a rebuild that makes nothing up); each older build's damage (`corrupt` and `v<N>`) offered, refused for any other file name, restored with grants, profiles, settings, records and secrets, or kept; a restore authorizing nothing (lost key; a fallback on its own record); starting over explicit and keeping both files; the replay record surviving every path. `registry_trust_tests.rs`: an unreadable replay record (damaged, or with duplicate keys) refusing installs, left as it is, and reset. `ext17_*` updated to the stricter policy (left in place, not moved) and the pin to version 4 with its values. **Each fix proven:** twelve mutations (a newer inventory moved again; an unreadable one taken for damage; one recovered with nothing to recover from; set-aside inventories ignored before a rebuild; the replaced inventory not kept; any backup restorable; a set-aside inventory applied unasked; starting over while in use; version 3 no longer read; dismissing deleting; an unreadable replay record read as nothing; or not refused) are each caught. `inventoryState.test.ts`, `registryTrust.test.ts`: the states and wording. UI on the mock: paused, retry, start over (warning, cancel, refused, done), offered, restored, kept. The installed application (`tests/real/marketplace.spec.ts`): a newer inventory paused and left byte for byte; found whole by "the newer Yavin"; an older Yavin's set-aside-and-rebuild offered and restored, the extension enabled, allowed and running again.

### Inventory migration, legacy integrity and recovery (EXT-17)

**Schema version 2.** The inventory's `version` had stayed 1 while EXT-07 (grants), EXT-09 (signature records), EXT-13 (profiles) and EXT-15 (`filesSha256`) added fields. Older Yavins ignore fields they do not know, so one that read a current inventory would drop them on its next write -- silently losing grants, profiles, trust records or files digests. Version 2 (`unchecked` on copies, `replaced` on records) makes every older Yavin refuse the inventory instead (`InventoryUnsupported`, kept aside). **Every change of what is persisted now bumps the version** and is migrated in `read_inventory`; `ext17_the_persisted_schema_is_pinned_to_its_version` lists every persisted field and every persisted enum value (`src-tauri/src/extension_inventory_v4.fields.txt`, version 4 since EXT-21) and fails when one is added without that.

**Migration from version 1** happens once, at start: the file as it was is kept as `inventory.json.v1-migrated-<ms>.bak`, then version 2 is written at once (and recorded as a recovery). A copy without a files digest is marked `unchecked`: `adopted` (an IDE-09 root folder), `rebuilt` (a store copy whose source is unknown: a rebuild) or `legacy` (installed by Yavin before EXT-15). Nothing is raised: signature records, grants, enabled state and profiles are kept as they were, and no digest is computed for files nobody checked. A second start finds nothing to migrate. A newer Yavin's inventory, once kept aside, is never restored or rebuilt over -- on any later start.

**What a copy without a files digest may do.**

| Copy                                   | What is known                                                                                 | Runs                                                                                                     | Shown                                                                   |
| -------------------------------------- | --------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------- |
| `filesSha256` (installed since EXT-15) | its files are the verified package's, checked on every use                                    | yes                                                                                                      | Verified Files; its signature record                                    |
| files changed since install            | not the package that was verified                                                             | no: its intact previous copy is used (with `replaced` saying which and why), or it is broken             | Files Changed / Using Previous Version; no signature                    |
| `legacy`                               | its package was verified when installed; its files were never compared                        | **no** since EXT-19 (Reinstall Required)                                                                 | Not Checked, with Reinstall; no signature (the record is kept, unshown) |
| `adopted`                              | no package on record                                                                          | **no** since EXT-19 (Reinstall Required)                                                                 | Not Checked, with Reinstall; no signature                               |
| `rebuilt` (or no reason recorded)      | nothing: the inventory and its last good copy were lost -- what stripping digests would cause | **no** (`IntegrityUnverified` from `host_copy`), even enabled; its declarative contributions still apply | Not Verified, with Reinstall                                            |

EXT-17 let legacy and adopted copies run; **EXT-19 refuses them** (below): no copy's code runs unless its files were checked against a verified package and Yavin's authenticated record of that verifies. A rebuilt copy was refused already, because a rebuild is exactly what an attacker who deletes the inventory would trigger.

**Revalidation is a reinstall** of the same version from its source, verified as any install is (checksum; Open VSX signature). If the copy in place has exactly the verified package's files, they are bound to it: `filesSha256` is recorded, `unchecked` cleared, and the fresh signature record (bound to the same package SHA-256 and source) kept. If they are not, that folder is neither reused nor kept to fall back on: the package gets a folder of its own (`<version>-<sha256>` or `<version>-<sha8>`, whichever is free) and the changed copy is removed once the install is kept. A signature record is never made from a matching digest: only a verification of the package makes one.

**What the user sees.** A copy that is not checked says so beside its status ("Not Checked -- It was installed before Yavin checked installed files … It runs. Reinstall it to have them checked."), and on its page with **Reinstall**. A recovered copy with code is **Not Verified** -- its status -- with "Its code does not run." and Reinstall; disabled, it is Disabled with the reason beside it. A fallback says "Using Previous Version -- Version 2.0.0 could not be used (its files changed …), so version 1.0.0 -- intact -- is used instead", with Reinstall 2.0.0. The page's Installed files row says which; the Signature row shows "Not shown" for files that were not checked, never "Signed".

**Threat model and open decisions.** None of these is solved by migration or hashing:

- **Someone who can write Yavin's extensions folder** can rewrite both the files and the inventory -- `filesSha256`, `unchecked`, signature records and grants included. The digest detects accidental or partial changes and changes by anything that does not also rewrite the inventory. Resisting that attacker needs integrity state outside their reach (an OS-protected store, or a key they do not hold). _Decision needed:_ whether to adopt one, and which; until then this is out of scope.
- **Yavin's registry index was unsigned** (until EXT-20): whoever could replace the index could replace both a package and its checksum. **EXT-20 signs it** under a pinned key, with rotation, revocation, expiry and replay protection (below).
- **Open VSX signatures do not establish publisher identity** -- only that open-vsx.org published those bytes (EXT-09).
- **Local packages are unsigned** and are never shown as registry-signed: a record must name the copy's source (EXT-15).

**Tests.** `extension_service_tests.rs` (`ext17_*`): a version-1 inventory upgraded once, marked, kept and not raised, a legacy copy still running; a reinstall binding a legacy copy; a reinstall over changed legacy files getting its own folder and never falling back to them; a rebuilt copy refused, after a restart too, until reinstalled; an adopted folder unchecked and never signed; a newer inventory refused on every start with nothing rebuilt; a fallback naming what it replaced, after a restart, until the next install; the persisted fields pinned. `marketplace.test.ts`: the statuses and wording. UI tests on the mock: a legacy copy reinstalled, a recovered copy Not Verified then reinstalled, a fallback reinstalled. The installed application (`tests/real/marketplace.spec.ts`): a version-1 inventory upgraded, the copy running and Not Checked, reinstalled and Verified; the inventory lost, the copy's code refused in the real host until reinstalled.

### Marketplace security -- what is and is not guaranteed

- **Transport:** HTTPS only, through the platform's TLS (Windows: SChannel, its certificate store). Every request is a path inside the configured registry; redirects are followed by Yavin, at most 3, each hop checked again, only to the registry's own origin (scheme, host and port: EXT-06) and only over HTTPS; responses are size-bounded and content-type checked (an HTML error page is refused). Extension manifests never supply download URLs. Plain HTTP is accepted only for a loopback registry in a `test-registry` build (the end-to-end test's), which is never shipped.
- **Integrity:** each package's SHA-256 and size are published in the index and verified before anything is unpacked. This proves the package is the one the index lists -- not who wrote it.
- **Signatures.** Yavin's own registry: the **index** is signed (EXT-20) under a key pinned in Yavin's release, so replacing the index and its checksums -- on GitHub, in transit or in a cache -- is refused; each package is then bound to the signed index by its SHA-256 and size. Packages are not signed individually, and whoever holds the registry's signing key can still publish a malicious package (key custody, below). Such a copy is shown "Verified registry metadata", never as a verified publisher. A registry with no pinned key installs no code. Open VSX: every package must carry the registry's Ed25519 signature under a key Yavin pins, or it is refused (EXT-09); that proves it is the package open-vsx.org published, not who wrote it.
- **Publisher identity:** the publisher is the id's prefix and the registry's display name; there is no verified-publisher mechanism.
- **Package validation:** path traversal (`..`), absolute, drive and UNC paths, backslashes, alternate data streams, reserved device names, links, encrypted entries, case-colliding duplicates, file/folder clashes, oversized and over-compressed contents and manifest/package mismatches are refused, and nothing of a refused package is left on disk.
- **Runtime:** an installed extension runs only in the extension host process under IDE-08's boundary (QuickJS, no filesystem/network/process APIs, mediated capabilities, memory and time limits) -- and, since EXT-10, that process runs in an OS sandbox (Windows: an AppContainer with no capabilities and a job; elsewhere extension code does not run).
- **Updates** are checked, never installed without the user.

**Tests.** `marketplace.test.ts` (index reading, search, filters, pagination, caching, offline, error mapping, compatibility, the search controller, the installer with the real extension host: install, refusals, mismatch, update, rollback, busy, disable/enable, uninstall with and without data, removability, trust, workspaces); `extension_package.rs` and `marketplace.rs` (every unsafe archive, the manifest id and version rule, HTTPS/redirect/content-type policy, a loopback download with each integrity failure and the index check, and every published registry package through the real validator); `extension_service_tests.rs` (EXT-02: listing and uninstall during an install, rollback, a crash after each step and the next start, a missing active copy, the host's folder, manifest mismatches, the id rule, duplicates, disabled state, migration and repeated recovery, failed and newer inventories, a tampered record); `identity.test.ts` and `extension_id.rs` (the shared id cases); `vsix_tests.rs` and `declarative.test.ts` (EXT-04: format detection, both kinds' marks refused, Windows names and traversal, entry-count and ratio limits on VS Code packages, every referenced file inside the package, identity and version, a package with nothing usable, the adapter's report, install and rollback through the inventory, contained resource reads, JSONC, theme mapping and precedence, snippets, disable and uninstall, the theme setting's fallback); `openVsx.test.ts` and `openvsx_tests.rs` (EXT-03, against a fake Open VSX: encoding and pages under any base, malformed and partial answers, rate limits, server errors, a timeout, oversized answers, redirects, version selection, origin, identity and checksum mismatches, a VS Code package refused, rollback, the view refusing before any download); UI tests on the mock with the test catalog read by the real provider; the installed application (`tests/real/marketplace.spec.ts`) installing, updating and uninstalling real registry packages through the real native installer and host; and opt-in network tests (`cargo test -p yavin-ide --lib live_ -- --ignored`): HTTPS to GitHub, the published registry end to end, and open-vsx.org (a search, a record, a checksum through its CDN).

## Terminal

The terminal was rebuilt module by module, TERMINAL-00 to TERMINAL-08 (the module plan below); all of them are done. This section says what runs and the **contract** it is built on. Future work is named as such where it comes up (Unix validation, a Problems parser, AI's controlled access).

### Current (what runs today)

| Layer   | Where                                                           | Responsibility                                                                                                                                                      |
| ------- | --------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Panel   | `src/components/layout/TerminalPanel.tsx`                       | renders the workspace's terminals: tabs, panes, toolbar, find bar, context menu, status line; panel-only state (height, the find text, the open menu)               |
| View    | `src/components/terminal/TerminalView.tsx`                      | one xterm.js attached to one existing session: replay then live output, ACK after parsing, input (paste through xterm), measurement, search, links, exit footer     |
| Helpers | `src/services/terminal.ts`, `terminalUi.ts`, `terminalHooks.ts` | open requests, generations, key bindings; the per-workspace view state and commands (`TerminalUi`); React hooks over both                                           |
| Native  | `src-tauri/src/terminal.rs`                                     | the session runtime (TERMINAL-01): `terminal_shells`, `terminal_open`, `terminal_write`, `terminal_resize`, `terminal_close`, `terminal_kill`, `terminal_close_all` |

The native side and the renderer speak only the contract below: there is no other terminal protocol.

**Native session runtime (TERMINAL-01).** One session is one PTY (portable-pty: ConPTY / Unix PTY) and the shell in it, run by four pieces:

- **The commands.** None waits on a shell.
  - Starting a shell, ending one and detecting shells run off the main thread.
  - `terminal_write` only queues input and `terminal_resize` only sets a size. Both stay on the main thread, which runs them in the order they were sent, so keystrokes reach the shell in the order they were typed. Async commands run concurrently and could reorder them.
- **A writer thread** per session, fed by a bounded queue of 64 requests.
  - A shell that stops reading its input gets that much queued.
  - After that `terminal_write` is refused with `WriteFailed`; nothing blocks, and no other terminal is affected.
- **A reader thread.** Every PTY read is handed, untouched, to the session's output stream (see "Output pipeline (TERMINAL-02)" below). Nothing is decoded natively.
- **A reaper thread.** It waits for the shell, then:
  1. ends whatever the shell started;
  2. hangs up the PTY;
  3. lets the output drain, for at most 3 s;
  4. closes the output, so no chunk can follow;
  5. reports `TerminalExit`, or `TerminalErrorEvent` if the process could not be waited on;
  6. removes the session.

  The 3 s limit exists because ConPTY keeps its output open until its console host finishes, and a host still waiting for an answer to its first cursor-position query (a terminal killed the instant it was created) may never finish.

- **Process trees.** The shell and everything it starts are contained together.
  - On Windows: a kill-on-close Job Object, which `ide-workspace`'s LSP job now shares. The shell is put in the job right after it starts; portable-pty cannot start it suspended, so a process it started in that instant would escape. The job's handle closes when Yavin ends, however it ends, which ends the tree.
  - On Unix: the shell's own process group (portable-pty makes the shell a session leader).
    - A kill is `killpg(SIGKILL)`.
    - If Yavin dies, the kernel closing the PTY hangs up the session; there is no Unix equivalent of kill-on-close.
- **Ending a generation.**
  - `terminal_close` hangs up and kills after a 2 s grace.
  - `terminal_kill` ends the tree now.
  - When the shell exits by itself, what it started ends with it.
- **The session map** is locked only to find, add or remove a session. Each session has its own locks, so one terminal never waits on another.
- **Generations are enforced natively.**
  - An open must name a generation newer than any its id had, and opening a newer one replaces (ends) the older.
  - Write and resize must name the current generation (`StaleGeneration` otherwise), and the session must still run (`SessionEnded`).
  - Close and kill naming any other generation do nothing.
- **Workspaces are enforced natively.**
  - An open must name the window's workspace (`WorkspaceSpec`'s `workspace_id`, the renderer's `WorkspaceId`; `empty:` with none), or it fails with `InvalidWorkspace`.
  - Entering another workspace does **not** end the sessions of the one left (TERMINAL-03): their views detach and the workspace's TerminalService keeps them.
- **Lifecycle.**
  - A session that ends by itself keeps its stream's bounded replay until it is closed, so a view can still attach and see how it ended; a session closed or killed lets go of it at its end.
  - A page reload closes leftover shells before the first new one opens.
  - App exit closes every shell.
- **Failures are typed** (`"Cause: message"`). OS failures are described by kind (`TerminalError::from_io`), never by the OS's own text.

**Still to come.**

- More than one window following one session (the subscription model allows it; nothing opens a second window yet).

### Workspace Terminal Service (TERMINAL-03)

```text
WorkspaceManager ── WorkspaceId ──> TerminalService (src/services/terminalService.ts)
  (terminalServices: one per        ├─ Map<TerminalId, session record>   state, metadata, generation
   WorkspaceId, for the window)     │    └─ lifecycle subscription        Running, Exiting, the end
                                    └─ attachments (views)               replay, live output, ACKs
                                         └─ native session (T01) + output stream (T02)
TerminalUi: how they are shown (panes, split, focus, zoom, find, bells, notices) -- view state.
TerminalPanel: renders them. TerminalView: one xterm.js attached to one session.
```

**Ownership.** The TerminalService of a workspace owns its sessions.

- **Records and identity.** A session's record is keyed by `TerminalId` in a `Map`. Its identity is the session id together with the workspace: a service holds only its own sessions, and refuses an id that belongs to another workspace (`InvalidWorkspace`). It never looks a session up by id alone.
- **What a record holds:** generation, state, title, shell and launch settings, folder, pid, dimensions, exit code or error, and how many views are attached.
- **What it never holds:** a native handle, a process, an xterm instance or React state.
- **Reading it.** `getSnapshot()` returns immutable views of the sessions, enough to render the tabs; `subscribe(listener)` reports state changes and never per-byte output. React reads the service through `useSyncExternalStore`; the service itself knows nothing of React or Tauri (the native side is injected).
- **View state is not session state.** Active terminal, split, focus, bells, find and zoom are the renderer's (TerminalUi, TERMINAL-04), never a session's.

**Lifecycle.** One path, owned by the service:

1. create the record (`Spawning`);
2. allocate a generation;
3. `terminal_open`, with the service's own lifecycle-only subscription;
4. apply the lifecycle messages (`Running` with its pid, `Exiting`, then exactly one end) through `applyEvent`.

`applyEvent` validates every message before it changes anything: the session must be this service's, the generation current, the step one the state machine allows. Anything else is dropped. `restart` is a new generation of the same session. `close` and `kill` end it and forget it.

**Attach and detach.** A view attaches to a session (`terminal_subscribe` on its own channel).

- It is first sent the session's bounded replay, then live output. Each chunk is validated against the view's own stream (generation, sequence, starting where the replay starts), then acknowledged once xterm has parsed it.
- Detaching (unmounting) only unsubscribes: the session goes on.
- Attaching to a session that has ended replays its output and its end, and revives nothing.
- Several views may attach to one session; each has its own window and acknowledgements, and detaching one leaves the others.

**Replay boundary.** Replay is "enough recent output to redraw a remounted view", never a history:

- the last 256 KiB of output (`LIMITS.replay_bytes`), plus the generation's `Running` and its end;
- kept natively in the generation's output stream, in memory only;
- dropped when the session is closed, or when the generation is replaced.

Replay is never written to disk, and sessions are never restored across a reload or restart. TERMINAL-07 keeps only configuration and layout.

**Workspace switch.** The workspace's context is disposed, but its TerminalService is not:

- the panel is remounted, so A's views detach;
- A's shells keep running;
- B's service is its own;
- opening A again finds A's service with its sessions; views attach, are replayed, and continue live.

No process is started again because a view remounted.

**Workspace disposal.** `terminalServices.dispose(id)` disposes a workspace's terminals:

- it refuses everything from then on (`InvalidWorkspace`);
- detaches every view;
- kills every session natively and forgets it;
- ignores any late message.

Today the window's end does this implicitly: a reload closes every leftover shell, and exit closes every shell. There is no "close this workspace" action yet that calls it.

**Reload.** The page's services go with the page; the next page closes the shells the last one left (`terminal_close_all`, once, before its first open). Terminals are never restored across a reload or restart: TERMINAL-07 keeps their configuration and layout, never their sessions.

### Renderer (TERMINAL-04)

```text
TerminalService (per WorkspaceId)  sessions: identity, state, lifecycle, output stream, replay
TerminalUi      (per WorkspaceId)  view state + commands: panes (primary, secondary), focus,
                                   split ratio, zoom, find, bells, per-terminal notices and
                                   matches, the registry of mounted views
TerminalPanel                      renders both; owns only height, find text, the open menu
TerminalView                       one xterm.js on one existing session
```

- **The renderer is a view.** Mounting a TerminalView renders an existing session and never starts a shell; unmounting detaches it and never ends one.
  - React reads the service and the UI through `useSyncExternalStore` (`terminalHooks.ts`).
  - Neither the service nor the UI is ever made by a component: both are the workspace's (`workspaces.ts`), made once per WorkspaceId for the window.
- **Output bypasses React.** A session's replay and live output go from its view's channel straight to `term.write`, and each chunk is acknowledged in xterm's write callback. Output changes no React state and re-renders nothing; only state changes (a session starting, exiting, renamed; a pane or zoom change) do.
- **Panes always name real sessions.** TerminalUi reconciles its panes with the service's sessions on every change:
  - a pane never names a session that is gone;
  - the two halves of a split are never the same session;
  - closing the left pane's terminal moves the right one over.

  Choosing a tab focuses that terminal's pane if it is on screen, and stepping skips the other pane's terminal.

- **Every action names its terminal.** The menus, the toolbar and the context menu act on an explicit TerminalId: the context menu on the terminal it was opened on, the toolbar on the focused pane's. They act through TerminalUi or the service; the window-wide `requestTerminal` channel is gone. The Terminal menu and the Explorer's "Open in Integrated Terminal" call the workspace's TerminalUi directly.
- **Per terminal, never shared:**
  - The status line is the focused terminal's own: its notice, otherwise its state.
  - Bells, notices and search results are kept per terminal.
- **Input goes through xterm.** A paste is `term.paste` (bracketed when the program asked for it, newlines normalised), then `onData`, then `TerminalService.write`, which splits it to the contract's limits.
- **Resize:** the view measures and the service resizes. A size taken while the shell is spawning is sent once it runs; an unchanged size is never sent.
- **Shortcuts.** `matchesShortcut` also matches a punctuation key by its physical key (`event.code`), so `Mod+Shift+\`` works although Shift makes the key `~`.
- **Workspace switch.** The panel is remounted, so views detach and xterm instances are disposed; sessions, panes, split, zoom and titles stay with the workspace. Coming back reattaches each session (replay, then live). Nothing is closed, killed or started again.

**T04 → T05.** TERMINAL-05 owns shells and profiles (below). The find text is not kept across a remount. Panel height is kept since TERMINAL-07 (it is the TerminalUi's).

### Shells and profiles (TERMINAL-05)

T05 is shell **launch configuration**: which shell, with which arguments, folder and environment, as a login shell or not. It knows nothing of what happens inside the shell -- command boundaries, the shell's own idea of its folder (OSC 7/133) are TERMINAL-05A.

```text
discovery (native terminal_shells)     what shells are there: found or not (and why), the default
ProfileRegistry (window, terminalProfiles.ts)
  built-in profiles                    one per discovered shell; read-only; unavailable ones marked
  user profiles, user default          kept by the terminal settings (TERMINAL-07)
WorkspaceProfiles (per WorkspaceId)    + workspace profiles, workspace default; resolve()
TerminalUi.newTerminal(profileId?)  -> TerminalService.open({ profile }) -> native open (T01)
```

- **Discovery is not profiles.** Native `discover_shells()` reports each candidate:
  - name, path, kind (cmd, powershell, pwsh, bash, zsh, fish, sh), platform;
  - whether it is available, and if not, why;
  - whether it is the platform default.

  The candidates per platform are:

  | Platform | Candidates                                                                                                                                                       | Default                       |
  | -------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------- |
  | Windows  | `%COMSPEC%` cmd; PowerShell 7 (on PATH or under Program Files); Windows PowerShell; Git Bash (both Program Files and the per-user `%LOCALAPPDATA%\Programs\Git`) | the Command Prompt, as before |
  | Unix     | `$SHELL`, `/bin/zsh`, `/bin/bash`, `/usr/bin/fish`, `/bin/sh`                                                                                                    | `$SHELL`                      |

  The available ones are the native allowlist.

- **Profiles describe how a shell starts**, and own no session, process, output or view state. A profile is the contract's `TerminalProfile {id, name, executable, args, cwd, env, login?}`, with one type end to end. The registry adds its scope (built-in, user, workspace) and whether it can start here. Sessions keep an immutable copy of their profile (a restart launches it again) and show its id and name.
- **Built-in profiles** are one per discovered shell, with stable ids (`builtin.<kind>`). They are read-only, and offered even when unavailable, marked with the reason. An unavailable one is never launched or silently replaced by another shell under its id.
- **Validation.** A profile is configuration, not permission:
  - its executable must be one of the shells discovery found;
  - its arguments stay a structured list, never joined into a command line;
  - names are 1-64 characters; environment names are non-empty, without `=`, CR, LF or NUL.

  Ids are unique across scopes, and built-in profiles cannot be changed or removed. The native side still checks the shell, folder, arguments and environment at launch, and the process model (Job Object or process group, cleanup, generations, workspace ownership) is untouched.

- **Default precedence:**
  1. the profile asked for (an unavailable one fails, `ShellUnavailable`);
  2. the workspace default;
  3. the user default;
  4. the platform default;
  5. the first available.

  Unavailable defaults are skipped. With none available, the result is a typed `ShellUnavailable`.

- **Folder precedence:**
  1. the folder asked for (Explorer's "Open in Integrated Terminal");
  2. the profile's folder;
  3. the workspace root (home, with no folder open).

  A relative folder is relative to the workspace root. It must exist (`InvalidCwd`), and a terminal never starts somewhere else instead.

- **Environment:** ordered `NAME=value` overrides on top of the inherited environment. An entry adds a variable or replaces it; removing an inherited variable is not supported. Values are never logged.
- **Login shells:** `login: true` is translated natively into the shell's own flag (`-l` for bash, zsh, fish and sh, Git Bash included), placed before the profile's arguments. It is refused, as a typed `ProtocolError`, for cmd and PowerShell: Windows has no login-shell concept to translate to.
- **UI.** The panel's shell menu lists every profile (unavailable ones disabled, with the reason as a tooltip) and opens a small "Terminal profiles" dialog. The dialog lists, opens, makes, edits and deletes user and workspace profiles, and sets the user or workspace default. A terminal's tab says which profile it runs.
- **Tested on Windows only.** The Unix discovery candidates, `$SHELL` default and `-l` login flag are written and unit-checked by kind, but have not run on Unix; a Unix CI job should run `terminal::tests` there.

**T05 → T05A.** TERMINAL-05A owns shell integration: OSC 7 (the shell reporting its folder) and OSC 133 (command boundaries). T05 knows neither.

### Shell integration (TERMINAL-05A)

The three layers are separate:

- T05 is shell **launch configuration**: which shell starts, and how.
- T05A is **runtime shell integration**: what the running shell says about itself.
- T06 is **IDE integration**: what the rest of Yavin does with that.

T05A reads what the shell reports. It acts on none of it.

```text
PTY reader -> OutputStream::push (T02)
               └─ OscScanner (terminal_shell.rs): one per generation, sees every byte once, in order
                    output bytes unchanged ─────────> views (xterm ignores OSC 7/133)
                    TerminalMessage::Shell ─────────> every subscriber, in order with the output,
                                                      never replayed
TerminalService.applyEvent (per workspace)
   └─ reduceShell (terminalShell.ts) -> session view .shell   (the one interpretation)
TerminalUi / TerminalPanel: status line reads view.shell        (views never parse OSC)
```

**Where it is read.** The scanner runs natively in the output pump, once per generation. It never changes, removes or holds back a byte; a sequence split across reads anywhere is found once, at its end. Payloads over 4 KiB are abandoned rather than buffered. Each finding becomes a `shell` message:

- shape: `{sessionId, generation, signal, uri?, local?, exitCode?}`;
- `signal` is one of `cwd`, `prompt`, `input`, `executing`, `finished` or `invalid`;
- it goes into the T02 stream right after the bytes that carried it, so it is ordered with the output;
- it goes to every subscriber, lifecycle-only ones included;
- it is not kept in the replay ring;
- it carries no `seq`, and the contract accepts it only while the session is `Running` or `Exiting`.

The TerminalService interprets these messages, and nothing else does. A view's own channel receives them too, but it ignores them.

**Untrusted metadata.** A signal changes only the session's `shell` state. It never:

- runs a command, or opens or writes a file;
- changes a profile, the workspace or its ownership;
- calls Git or another application.

Yavin never edits a shell's startup files (`.bashrc`, `.zshrc`, PowerShell profiles, `config.fish`, Git Bash's). A shell reports only if the user has configured it to.

**OSC 7, the shell's folder** (`ESC ] 7 ; file://host/path BEL|ST`).

- The native side checks the URL: it must start `file://`, be at most 2,048 characters, and contain no control characters.
- The native side decides `local`: the host is empty, `localhost`, or this machine's name.
- The renderer reads it with `resource.ts` (`parseUri`/`fsPath`); there is no second normalization. `cwdFromOsc7` answers one of:
  - `local` (a path);
  - `remote` (another host, which **never** becomes a local path);
  - `unmapped` (Git Bash's MSYS paths with no drive, such as `/tmp`, or a bare POSIX path from a Windows shell);
  - nothing, when the URL is unreadable. The previous folder is then kept, and the miss is counted.
- MSYS drive paths (`/c/x`, `/cygdrive/c/x`) map to `C:/x` for Git Bash. Whether a shell writes MSYS paths comes from its profile: a bash, zsh or sh at a Windows path.
- Percent-encoding is decoded. A literal space, as Git Bash writes it, is read as is. A stray `%` that is not an escape makes the URL unreadable.

**Folder precedence** (`terminalFolder`):

1. the shell's last local report;
2. otherwise, where the session was started (`view.cwd`, which is also where a restart starts again).

A remote or unmapped report gives no local folder (`null`): the shell is no longer where it started, and Yavin does not guess.

**OSC 133, command boundaries** (`ESC ] 133 ; A|B|C|D[;status]`). The command state machine is `idle → prompt (A) → input (B) → executing (C) → completed (D)`. It is tolerant:

- a `D` with no command running is ignored (bash's first `PROMPT_COMMAND` sends one);
- a repeated `C` is the same command;
- a new `A` or `B` while a command runs ends it with no status;
- a `C` without `A` or `B` still starts a command;
- a `D` whose status is not a number finishes the command without one.

Each command record holds an id (counting across generations), `startedAt`, `finishedAt` and `exitCode`. Only the current command and the last finished one are kept; there is no history and no persistence. A command's text is never reconstructed from the screen. Its exit status is separate from the session's: a `Running` session can have a last command that exited 1.

**Integration states** (`view.shell.integration`):

| State         | Meaning                                                                                                                                      |
| ------------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `available`   | The profile's shell can report (bash, zsh, fish, pwsh, Windows PowerShell), and has not yet this generation.                                 |
| `active`      | A valid signal has arrived this generation.                                                                                                  |
| `unsupported` | A shell with no integration (cmd, sh, an unknown or default shell). It is still a full terminal. If one reports anyway, it becomes `active`. |
| `error`       | Only unreadable sequences so far. A valid signal makes it `active`.                                                                          |
| `disabled`    | Turned off by the setting (TERMINAL-07) when the terminal started. Every signal is ignored.                                                  |

A terminal works the same in every state; integration only adds information.

**Generations, restarts, views.**

- Signals are validated like every lifecycle message: this workspace's session, the current generation, and a contract-valid message. A stale generation, another workspace's session or a malformed signal changes nothing.
- A restart (`launch`) starts the shell state again (folder, command, integration), keeping only the command-id counter.
- A detached view leaves the state with the service. A view attaching later reads the current state; old signals are never replayed to it.

**UI.** The status line shows the focused terminal's own state:

- `Running · Running a command`;
- `Running · Last command exited with N`;
- `Running · Shell integration: unreadable sequences`;
- the shell's reported folder (a local path, `host (remote)`, or a note that it has no Windows path).

Nothing is shown for a shell that has not reported.

**Tests.**

- `terminal_shell.rs`: OSC 7 and 133 parsing, splits at every offset, malformed and oversized input.
- `terminal_stream_tests.rs`: ordering with the output, and no replay.
- `terminal_tests.rs`: a real Git Bash configured through environment variables only (`PROMPT_COMMAND`, `PS0`, `PS1`, with `--norc --noprofile`). It reports its folder and the boundaries of a failing command. A shell without integration sends nothing.
- `terminalShell.test.ts`: OSC 7 mapping, the state machine, integration states, and the service's generations, restarts, detach and reattach.
- `terminal.spec.ts`: the status line, per terminal, reset on restart.

**T05A → T06.** T06 is IDE integration: it uses the folder and the command boundaries (revealing the terminal's folder in the Explorer, file links, Git's refresh). T05A only provides them. It persists nothing: no command history, and no integration setting (that is TERMINAL-07).

### IDE integration (TERMINAL-06)

The layers:

- T05A: runtime shell integration.
- **T06: ordinary IDE integration.**
- T07: persistence and settings.
- T08: production hardening.

The terminal becomes a part of the IDE without owning any other part. It reads facts from the other subsystems and asks their owners to act; no other subsystem's state moves into the terminal.

```text
Explorer menu (a resource) ─┐                                  ┌─> TerminalUi.openIn(cwd)   reuse or new
Editor (document)  ─────────┼─ terminalIde.ts (pure, resource.ts) ┤
Terminal menu / palette ────┘                                  └─> TerminalUi / TerminalService
focused terminal ── view.shell (T05A) ── revealableFolder ──> ExplorerStore.reveal (owner of selection)
output line (hover) ── findPathLinks ── resolvePathLink ──(click)──> openLocation (DocumentService, editor)
TerminalService ── a command finished (OSC 133) ── watchFinishedCommands ──> bumpGitRevision (Git's refresh)
```

**Ownership is unchanged.**

| Owner                            | Owns                                                               |
| -------------------------------- | ------------------------------------------------------------------ |
| Filesystem                       | disk facts                                                         |
| `resource.ts`                    | path identity                                                      |
| DocumentService                  | content and dirty state                                            |
| Git                              | Git state                                                          |
| ExplorerProvider / ExplorerStore | projection / expansion, selection, focus                           |
| Problems                         | diagnostics                                                        |
| TerminalService                  | sessions and their runtime metadata                                |
| TerminalUi                       | terminal view state, now including which terminal has the keyboard |

`terminalIde.ts` holds no state. Its functions take facts and answer what they mean.

**Explorer → terminal.** "Open in Integrated Terminal" on:

- a folder starts in the folder;
- a file starts in the folder holding it;
- the tree's root, or its background, starts in the workspace root.

The Explorer passes the resource (`{path, isDir}`) and nothing else. The window works out the folder with `terminalCwdFor` (`fileUri`/`dirname`), never by trimming a string, and nothing is quoted for a shell (the folder is a structured `cwd`, T05). The profile is never changed.

**Editor → terminal.** "Open Integrated Terminal Here" (`terminal.openHere`) uses the folder of the document in front:

- a document on disk: its own folder (`editorTerminalCwd`);
- an untitled or proposed document: the workspace root, since it has no folder of its own (a proposed file's folder may not exist yet).

It reads the document's resource, never a tab label.

**Reuse.** IDE actions go through `TerminalUi.openIn(cwd)`. A terminal is shown again, rather than a new one started, when all three hold:

- it is `Running`;
- its shell has reported (OSC 7) that it is in that very folder (`samePathString`);
- it is not running a command.

A shell that never reported its folder is never assumed to still be where it started, so asking again starts another. "New Terminal" always starts one. There is no separate pool: reuse is a lookup over the service's sessions.

**Terminal → Explorer.** "Reveal Current Folder in Explorer" (Terminal menu, palette, and the terminal's context menu) reveals the folder of the terminal in front, but only one its shell reported (`revealableFolder`) that is local and inside a workspace folder. It then calls `ExplorerStore.reveal`, which owns expansion and selection. Every other case shows nothing and says why:

- never reported, which includes shells without integration: the folder it was started in is not used, because the shell may have left it;
- reported remote (`host`);
- unmapped MSYS;
- unreadable;
- outside the workspace.

The shell's folder is session metadata. It never overwrites a profile's folder, the workspace root or any setting.

**Terminal → editor (file links).** A link provider registered on xterm (`registerLinkProvider`) sits next to the existing web-link addon, which still handles URLs and is unchanged. When the pointer is over a line, `findPathLinks` reads it. It offers only:

- absolute paths (`C:\x\a.ts`, `/home/a.ts`) or relative ones with a separator (`src/a.ts`, `./a.ts`, `../a.rs`);
- whose last segment has an extension starting with a letter;
- optionally followed by `:line` or `:line:column`.

It leaves alone:

- bare names (`a.ts`) and folders;
- numbers (`100/200.5`);
- URLs;
- UNC paths, which could reach another host;
- other compilers' position forms: `a.ts(3,4)` links the path without a position.

`resolvePathLink` then resolves the candidate:

- through `resource.ts`, relative to the terminal's folder (the shell's report, else where it started, if that was the workspace root);
- mapping Git Bash's MSYS spellings;
- only to a file inside a workspace folder. Anything else is not underlined.

Only a click opens it, through the editor's own `openLocation`: DocumentService opens the file, and the editor selects the line. A file that is missing fails the way any open does. Output can never run, write, change the workspace or Git, or open anything outside the workspace.

**Git boundary.** The terminal never runs, parses or imitates Git. Files a command changes reach Git the way any external change does: the resource watcher's batch refreshes the Explorer, DocumentService and Git (`bumpGitRevision`). Git's own files are not watched, though, so a `git commit` typed in a terminal would show only on the next refresh. So when a command finishes (OSC 133 `D`, T05A), `watchFinishedCommands` asks Git for its usual refresh:

- once per finished command;
- never per output chunk;
- never for a shell without integration, where the watcher and window focus still cover it.

**External file changes and dirty documents.** Nothing is faked or forced. The watcher reports what a command changed. DocumentService reconciles open documents as it always does: it flags an external change on a dirty document rather than overwriting it. The terminal does nothing to documents.

**Problems boundary.** T06 does not turn output into diagnostics. A future, structured parser (command → parser → Problems) belongs to Problems. File links are navigation only and add nothing to Problems.

**Commands.** These are the canonical `terminal.*` commands in the Terminal menu and the palette. They act through the workspace's TerminalUi and TerminalService, never the native side directly.

| Command                 | Label                             | Enabled when                                                                      |
| ----------------------- | --------------------------------- | --------------------------------------------------------------------------------- |
| `terminal.new`          | New Terminal                      | always                                                                            |
| `terminal.openHere`     | Open Integrated Terminal Here     | a document is in the editor                                                       |
| `terminal.focus`        | Focus Terminal                    | always; starts a terminal if there is none                                        |
| `terminal.toggle`       | Show / Hide Panel                 | always                                                                            |
| `terminal.split`        | Split Terminal                    | always                                                                            |
| `terminal.revealFolder` | Reveal Current Folder in Explorer | a terminal is in front                                                            |
| `terminal.clear`        | Clear Terminal                    | the panel shows a terminal                                                        |
| `terminal.find`         | Find in Terminal                  | the panel shows a terminal                                                        |
| `terminal.copy`         | Copy Selection                    | a terminal has the keyboard                                                       |
| `terminal.paste`        | Paste into Terminal               | a terminal has the keyboard                                                       |
| `terminal.selectAll`    | Select All in Terminal            | a terminal has the keyboard                                                       |
| `terminal.rename`       | Rename Terminal…                  | a terminal is in front                                                            |
| `terminal.restart`      | Restart Terminal                  | a terminal is in front                                                            |
| `terminal.close`        | Close Terminal                    | a terminal is in front; ends the shell gently (`terminal_close`)                  |
| `terminal.kill`         | Kill Terminal                     | a terminal is in front; ends the shell and its process tree now (`terminal_kill`) |

The id once named "Close Terminal" was `terminal.kill` but closed gently. The ids, the labels and the context menu now say what each one does.

**Keyboard shortcuts** use the existing `AppCommand.shortcut` and the window's one handler. Two flags were added:

- `scope: "terminal"`: the focused terminal handles the key itself (Find Ctrl+Shift+F, Copy Ctrl+Shift+C, Paste Ctrl+Shift+V). The window's handler never runs these, so outside a terminal the same keys keep their editor meaning (Search in Files, and so on). The menus and the Help list still show the key.
- `skipShell`: the key is the IDE's even inside a terminal (the Command Palette, Ctrl+Shift+P, and the panel toggle, Ctrl+`). xterm does not handle it or send it to the shell, so it reaches the window's handler. Before this, xterm consumed both: Ctrl+` typed a NUL into the shell.

Terminal keys never fire when the terminal does not have the keyboard: they live in xterm's own key handler.

**Focus.** These are distinct facts:

| Fact                        | Where it lives                           |
| --------------------------- | ---------------------------------------- |
| the panel is visible        | the window's `isTerminalOpen`            |
| a view is mounted           | `TerminalUi.registerView`                |
| a terminal is in front      | `TerminalUi.focusedId`, the focused pane |
| a terminal has the keyboard | `TerminalUi.keyboard`                    |
| a session exists            | `TerminalService`                        |

`keyboard` is reported by the view that owns xterm's DOM (its textarea's focus and blur), never by another component inspecting the DOM. Opening the palette records which terminal had the keyboard, so a command chosen there (Copy, Paste) applies to it, as in any editor. "Focus Terminal" is a request (`TerminalUi.requestFocus`), on the same pattern as Find: the panel focuses the terminal in front once it is shown. A request made while the panel was mounted for another visit is not replayed.

**Workspace isolation and lifecycle.**

- Every command reads the workspace in the window (`useWorkspace`) and its TerminalUi. An id from another workspace is refused by its service (`InvalidWorkspace`). Signals and late answers are checked per session and generation (T03, T05A).
- Switching workspace detaches views; the shells go on (T03), and the panel's comment now says so. The other workspace's panel starts its own terminal, and commands there reach only its terminals.
- Unmounting the panel only detaches. `TerminalServices.dispose(id)` ends a workspace's terminals. The window's end ends them all natively: this is the application-shutdown path, unchanged.
- A stale comment by the panel said unmounting closed the shells; the code has only detached since T03, and the comment now says so.

**Notifications.** Failures of an explicit action (reveal, open, an unusable cwd) go to the window's existing error banner (`reportError`). Ordinary output never notifies. A non-zero exit is a command's result, not a failure: the status line shows it and nothing else does. `TerminalError` stays reserved for infrastructure failures.

**Multi-root.** The window opens one folder today. "Inside the workspace" means inside one of `WorkspaceContext.folders`, and a relative link with no known folder is not offered. Nothing guesses which root a path belongs to.

**Performance.** There is no polling and no scanning:

- Links are computed only for a hovered line.
- Git is refreshed only on a finished command.
- React updates only on state changes (focus, sessions), never on output.
- There is one key handler per xterm, as before, and one OSC parser, native (T05A).

**Tests.**

- `terminalIde.test.ts` covers:
  - Explorer and editor folders;
  - reveal for local, remote, unmapped, invalid, unknown and outside folders;
  - link finding (supported and ambiguous) and resolution;
  - Git refresh per finished command, not per output;
  - reuse;
  - keyboard focus;
  - kill vs close;
  - workspace isolation and disposal.
- `terminal.spec.ts` covers:
  - Explorer root and file;
  - the editor action, with a file and with untitled;
  - reveal (unknown, remote, local);
  - palette enablement and keyboard context;
  - Ctrl+` in a terminal;
  - Focus Terminal;
  - clicking a printed path to open it at its line, while an outside path is not a link;
  - the Git refresh;
  - commands after a workspace switch.

**Deliberately not done.** Terminal path parsing stays at: a candidate, then an explicit click, then resource resolution, then `openLocation`. Links on wrapped lines, column offsets from wide characters, and richer diagnostic syntax are left out on purpose, so that T06 does not grow into a terminal parser.

**Validation limitation (pre-existing).** On a cold dev server, the first UI test of a run can exceed its wait: the first page load compiles the editor and the terminal panel. This was seen on the multi-repo "switch 15 times" test, which fails the same way on the commit before T06, and once on a T06 test that then passed three times. It is environmental, not terminal behaviour. The final integration gate should warm the server before timing anything.

**T06 → T07.** T07 persists what T06 keeps in memory: profiles and defaults, an integration on/off setting (`disabled`), and panel layout. T06 stores nothing.

### Persistence and settings (TERMINAL-07)

T07 makes the existing terminal behavior durable; it adds no terminal behavior. The only new switch is the integration setting, whose `disabled` state T05A already defined.

| Kept across restarts                                      | Never kept                                                      |
| --------------------------------------------------------- | --------------------------------------------------------------- |
| user profiles, workspace profiles                         | sessions, PTYs, processes, pids, generations                    |
| user default, workspace default                           | output, scrollback, the replay buffer                           |
| font size, split ratio, panel height                      | the shell's reported folder, the current command, exit statuses |
| shell integration on/off (user), and a workspace override | xterm instances, focus, find, bells, notices                    |
| the format's version                                      | built-in profiles (discovery makes them each time)              |

**Where.** These are this installation's preferences, not part of a project, so they live in the webview's storage, as the minimap's preferences and Git's repository lists already do. Nothing is written into a workspace.

```text
yavin.terminal.user                      {version, profiles, defaultProfile, shellIntegration, layout}
yavin.terminal.workspace:<WorkspaceId>   {version, profiles, defaultProfile, shellIntegration|null, layout}
```

```text
terminalSettings.ts  (one store per window: `terminalSettings` in workspaces.ts)
   ├─ ProfileRegistry (T05)  reads user profiles and default once; workspace ones when a workspace is first used
   │                         writes them back on every change
   ├─ TerminalUi (per workspace)  starts from its layout (else the last one used, else defaults)
   │                              saves it when it changes; asks whether integration is on at each launch
   └─ the window                  shows what went wrong reading or writing, once (`takeProblems`)
```

**Scope.**

- Profiles and defaults are user or workspace, as T05 defined them. A workspace's own profiles and default exist only in that workspace.
- Integration: the workspace's override (`null` means "as the user setting"), else the user setting, else on.
- Layout: each workspace keeps its own, and the user record keeps the last one used, which a workspace with no layout of its own starts from.

**Running terminals are never changed by settings.**

- A session keeps the copy of the profile it started with (T05). Editing or deleting the profile, or changing the default, affects only later launches. A restart launches the same copy again.
- The integration setting is read when a terminal starts. Turning it off does not touch terminals already running, and a restart keeps how its terminal started.

**Restoring profiles.** A kept profile is restored as it was saved. It was validated as configuration when it was read: the same rules a launch uses, plus a valid id that is not `builtin.*`, and ids unique within the record and across scopes. It is not checked against discovery. Like any user profile, it can launch only while discovery finds its shell. Before discovery answers, or once its shell is uninstalled, it is listed but unavailable, with the reason. The default chain then skips it (T05). It is never launched under its name with another shell, and never deleted.

**Format and versions.** Every record carries `version` (1). Reading validates everything, field by field and profile by profile:

| Found                                                   | What happens                                                                                                                                        |
| ------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| nothing                                                 | the defaults                                                                                                                                        |
| unreadable: not JSON, not an object, no version         | the defaults. The stored text is copied to `<key>.corrupt` before anything is written back.                                                         |
| partly unreadable: a bad profile, field or layout value | that part is dropped and the rest is used. The original is copied to `<key>.corrupt` first, so a repair never loses data.                           |
| a newer `version`                                       | nothing is read, and the record is **never written over**. Changes apply until the window closes, so a newer Yavin's settings survive an older one. |
| storage blocked or full                                 | everything still applies for this window                                                                                                            |

In every case the problem is reported once, through the window's error banner, and the terminal works on.

**Writes.** Configuration (profiles, defaults, the integration setting) is written at once. Layout changes are written once they settle (300 ms), because a drag changes the height many times a second. Anything still waiting is written when the page goes (`pagehide`).

**UI.** The profiles dialog has a "Shell integration" section: the user setting, and the workspace's override (as above, on, or off). The panel's height now lives in the workspace's TerminalUi (`panelHeight`) instead of the panel's local state, so it survives remounts and restarts. A smaller window shows less of it without changing what is kept.

**Limits.**

- One window's storage: two windows writing at once keep the last write. Yavin opens one window.
- Settings are not synced between machines.
- A whole-split layout is not restored, because there are no sessions to put in it; the split ratio is.

**Tests.**

- `terminalSettings.test.ts` covers:
  - the format's round trip and defaults;
  - unreadable, partly unreadable and newer records;
  - storage that fails;
  - write timing;
  - integration precedence;
  - profiles and defaults across a restart, including a shell that is gone and deletions;
  - running terminals unchanged by edits;
  - layout limits and saving;
  - integration off for new terminals only;
  - no session data ever stored.
- `terminal.spec.ts` covers:
  - a reload keeps the profile, default, font and panel height but no terminal;
  - integration off survives a reload;
  - corrupt settings are reported and kept aside;
  - a newer version is left untouched.

**T07 → T08.** T08 is production hardening: the full suites, CI, the 50 MB stress test, the final integration gate, and documentation. It adds no behavior.

### Production gate (TERMINAL-08)

T08 audited the whole terminal subsystem and ran the final gate. It added tests, one CI step and documentation, and changed no terminal behavior.

**Audit.** None of the following were found:

- remnants of the pre-T03 architecture (no window-wide terminal channel, old native commands or global session arrays);
- TODOs left in terminal code;
- UI components calling native terminal APIs (the one `TerminalNative` adapter in `workspaces.ts` is the only caller);
- logging of output or environment.

There is one process launch: a structured executable, argument list, folder and environment, never a command line. OSC 7 and OSC 133 are metadata only. Output and file links never act without a click. A kept profile is configuration until it is launched. `terminal_stats` is a deliberate development diagnostic (T02) and stays. Five stale statements in this section were corrected:

- the module status;
- that persistence was a later module;
- ACKs and replay in the future tense;
- the side-band messages (`detached`, `shell`), now listed in the contract.

**Tests added.**

| Test                                                                   | What it checks                                                                                                                                                                                                                                    |
| ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `killing_a_terminal_ends_its_shells_children_and_grandchildren_by_pid` | A shell, child, grandchild and great-grandchild are recorded by pid from the process table, by ancestry from the test's own shell. After a kill, every one of them is gone.                                                                       |
| `several_shells_at_once_keep_their_output_apart_and_all_end`           | 2, 4 and 8 real shells started together: each shows only its own output, and every shell is gone after `close_all`.                                                                                                                               |
| `every_byte_survives_shell_integration_long_lines_and_line_endings`    | With the real limits: 4-byte UTF-8, CR/LF combinations, a 200 KiB line, NUL and invalid bytes, OSC 7/133 and other OSCs, and a trailing partial escape, cut at a prime size. The bytes are identical, and the signals are side-band and in order. |
| `terminalIntegration.test.ts`                                          | eight terminals with independent output, folder, commands, generation, resize and kill; several views of one session; open then immediate restart; late events after a workspace's disposal; reloaded settings followed by an open                |

The T07 "newer version" UI test now flushes through `pagehide`, with a positive control, instead of waiting out the write delay.

**Measured (Windows 11, debug build).**

| Stress (T02 stream, real limits) | Time   | Peak queued | Peak process working set |
| -------------------------------- | ------ | ----------- | ------------------------ |
| 1 MB, slow consumer              | 0.15 s | 960 KiB     | 8.9 MB                   |
| 10 MB                            | 1.7 s  | 1 MiB       | 9.4 MB                   |
| 10 MB, slow consumer             | 1.5 s  | 1 MiB       | 9.5 MB                   |
| 50 MB                            | 7.7 s  | 1 MiB       | 9.7 MB                   |

Memory is flat from 1 MB to 50 MB, and the queue never passes its bound. The UI's first test on a fresh dev server took 23.9 s; the same test on a warm server took 4.9 s.

**Gate results.**

| Check                                                 | Result                                                              |
| ----------------------------------------------------- | ------------------------------------------------------------------- |
| `npm test`                                            | 746 passed                                                          |
| `cargo test --workspace`                              | 565 passed, 19 ignored (the scale and stress tests, run separately) |
| terminal stress, including 50 MB                      | 4 passed                                                            |
| full UI suite, warm server                            | 394 passed, none flaky                                              |
| isolation and race tests ×3                           | TS 108 per run; UI 21 of 21                                         |
| Rust terminal tests ×3 (real shells)                  | 58 per run                                                          |
| fmt, clippy `-D warnings`, prettier, typecheck, build | clean                                                               |
| process leaks                                         | none                                                                |

The process leak audit lists shell-type processes created since the run began, with their ancestry, and stops nothing. Every survivor belonged to the tools running the gate, never to a test.

**CI.** The existing Windows job already ran every suite, real shells included. It now also runs the terminal stress tests, 50 MB included (`terminal_stream::tests::stress -- --include-ignored`).

**Platform coverage.** Windows (ConPTY, Job Objects, Git Bash, cmd, PowerShell) is executed. The Unix paths are written, and unit-checked where possible, but **not executed**:

- the PTY and process group (`killpg`);
- discovery of `$SHELL`;
- `-l` login shells;
- the `ps`-based branch of the containment test.

A Linux CI job would need the Tauri Linux system libraries and a Linux build of the bundled search tool (`resources/search/rg.exe` is Windows-only today). That is a cross-platform build task, not a terminal one, and it is left for when Yavin targets Unix.

**Known limitations.**

- The first UI test on a cold dev server can approach its timeout. This is environmental: the same tests pass on a warm server.
- Settings are per installation (webview storage), last write wins across windows, and are not synced.
- File links do not span wrapped lines or account for wide characters.
- Problems parsing, AI access, a Unix CI job and session restoration are not part of the terminal, by design or for later.

**T06 → AI.** There is none in T06: no tool calls, agent runs, approvals, ChangeSets or AI command history. When the AI architecture arrives, the terminal becomes a _controlled tool_ through it, with its own permissions and approvals. It is never reached directly through TerminalService.

### The contract (TERMINAL-00)

The contract is held in two places:

- `src/services/terminalProtocol.ts`
- the pure crate `src-tauri/crates/ide-terminal-protocol`

Both read and write the wire forms in `src/services/terminalProtocol.fixtures.json` identically, and each side's tests check that. The native runtime and the renderer's event router use it (TERMINAL-01).

**Identities.**

- `TerminalId` (a session; the events call it `sessionId`) and `SubscriptionId`: 1-128 characters of `[A-Za-z0-9._-]`.
- `Generation`: an integer from 1.
- `Sequence`: an integer from 0.
- Both numbers stay within 2^53 - 1, so JavaScript holds them exactly.
- `WorkspaceId` is the canonical one from `workspaceManager.ts`, carried natively as its string.

**Session state machine.** There is one state per generation:

```text
Spawning ──> Running ──> Exiting ──> Exited
    │           │           │
    └───────────┴───────────┴──────> Failed
```

| State      | Meaning                                                       |
| ---------- | ------------------------------------------------------------- |
| `Spawning` | The open was accepted.                                        |
| `Running`  | The process runs.                                             |
| `Exiting`  | The end was seen or asked for, and output still drains.       |
| `Exited`   | Final: the process ended and all of its output was delivered. |
| `Failed`   | Final: the generation ended through an error.                 |

No other step exists. In particular there is no going back, no `Running → Exited` without `Exiting`, and nothing after a final state.

**Generation semantics.** A generation is one incarnation of a session.

- **The requester chooses it.** The workspace's TerminalService picks it when it opens the session, so it recognises the generation's first event even if that event arrives before the open's answer.
- **It only ever increases for an id.** The native side refuses an open whose generation is not newer than every earlier one for that id.
- **It changes exactly when a new process may start under an id:**
  - the first open;
  - every restart;
  - every reopen of a closed id.
- **It does not change** on a resize, a subscribe or unsubscribe, or a view detaching from a session.
- **Disposing a workspace retires its sessions' generations for good.**
- **Stale requests.** A write or resize naming any generation but the current one fails with `InvalidSession`. A close naming one succeeds and does nothing.
- **Stale events.** Any event naming another generation, such as late output or a late exit of a replaced launch, is discarded by consumers and can never change the current session.

**Sequence semantics.** `seq` orders output within one generation.

- **Numbering.** The first chunk is 0, each next chunk is one more, and none is ever skipped or repeated.
- **A new generation starts again at 0.**
- **Only output chunks carry `seq`.** A lifecycle event never takes one.
- **The two end events, `TerminalExit` and `TerminalErrorEvent`, carry `lastSeq`.** It is the `seq` of the generation's final chunk, or `null` if the generation wrote nothing, so a consumer knows it has every byte.
- **Consumers reject out-of-order output.**
  - A `seq` below the next expected one is a duplicate, and is dropped.
  - A `seq` above it is a gap, which the protocol never allows; dropping output requires a protocol revision.
- **ACKs (TERMINAL-02) are cumulative.** An ACK acknowledges "every chunk up to and including `seq` N of generation G".

**Output protocol.** `TerminalOutputChunk { sessionId, generation, seq, bytes }`.

- **`bytes` are raw**, standard base64 inside JSON on the wire.
- **The raw-byte rule.** A chunk may end anywhere: inside a UTF-8 character, inside a CSI/ANSI escape, inside an OSC sequence. It may also hold several of them.
  - Nothing in the protocol decodes output.
  - The consumer feeds chunks in `seq` order to a streaming decoder (xterm's `write(Uint8Array)`), which keeps the partial tail.
- **The shape never changes.** TERMINAL-01 may send one PTY read per chunk; TERMINAL-02 may batch many reads into one chunk. The shape and the meaning of every field are the same either way.

**Events and their order.** For each generation:

- **Order.**
  - `TerminalStateChanged` to `Running` (with `pid`, or `null`) precedes any output.
  - Output chunks arrive in `seq` order.
  - `TerminalStateChanged` to `Exiting` may come before the last chunks, because output drains.
  - Exactly one end event comes last: `TerminalExit` (`Exited`, with `exitCode`) or `TerminalErrorEvent` (`Failed`, with `{code, message}`), each carrying `lastSeq`.
- **Nothing follows the end.**
- **A failed open has no events.** An open that fails returns its error and emits nothing for that generation.
- **Every event carries `sessionId` and `generation`.**
- **Two side-band messages carry no `seq` and never change the state.**
  - `detached` (TERMINAL-02) tells one subscriber it was let go (overflow), with how far it got. The session and its other subscribers go on.
  - `shell` (TERMINAL-05A) is a shell-integration signal, in order with the output. It is accepted only while the generation is `Running` or `Exiting`, and never replayed.

`applyEvent` in `terminalProtocol.ts` is the consumer's rule for all of this. It accepts or rejects one event with a reason (`other-session`, `stale-generation`, `duplicate`, `gap`, `after-end`, `illegal-transition`). A rejected event changes nothing.

**Requests.** Open, write, resize, close and kill are implemented natively (TERMINAL-01). A restart is an open of a newer generation of the same id, which replaces the older one. There is no separate restart command: TerminalService's `restart` is that open.

| Request   | Contract                                                                                                                                                                                                                                                                     |
| --------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `open`    | `{sessionId, workspaceId, generation, profile, cwd, dimensions}`. Answers the `TerminalSession` (`Spawning` or `Running`).                                                                                                                                                   |
| `write`   | `{sessionId, generation, data}`. Answering means the input was **queued** for the session's writer, never that the PTY took it, so no request waits on a blocked process. At most 64 KiB of UTF-8 per request; larger input is split at character boundaries (`chunkInput`). |
| `resize`  | The latest size wins. Only a `Running` generation is resized.                                                                                                                                                                                                                |
| `close`   | Gentle and idempotent.                                                                                                                                                                                                                                                       |
| `kill`    | Forced: the shell and everything it started.                                                                                                                                                                                                                                 |
| `restart` | `{sessionId, previousGeneration, generation, dimensions}`, keeping the profile and folder.                                                                                                                                                                                   |

**Dimensions.** `{cols, rows}`, whole cells.

- Valid sizes are 1-1000 each way.
- Zero, fractional or larger sizes are refused, not clamped. The renderer turns an unlaid-out panel into a real size first.
- Pixel sizes are layout, not contract.

**Subscriptions.**

- `subscribe {subscriptionId, sessionId, generation}`: the subscriber chooses its id (like a generation), and that generation's messages are delivered on its own channel alone. This is targeted delivery: there is no global broadcast.
- `ack {subscriptionId, sessionId, generation, seq}` is cumulative (see the output pipeline below).
- Several subscribers may follow one session.
- `unsubscribe` is idempotent and leaves the session and its other subscribers alone.
- A subscription that joins a running generation is first replayed what the generation retains (its `Running`, the last 256 KiB of output, and its end if it has ended), then continues live, with nothing twice (TERMINAL-02/03).

**Profiles.** `TerminalProfile {id, name, executable, args, cwd, env, login?}` (`login` since TERMINAL-05; see "Shells and profiles").

- These are only what the launch already carries.
- `env` is ordered pairs.
- A login shell is requested with `login`, which the native side translates into the shell's flag.
- The validation rules are the launch's own: no line breaks or NUL, and environment names without `=`.

**Errors.** A `TerminalError` is `{code: TerminalErrorCause, message}`.

- **Causes:** `InvalidSession`, `InvalidWorkspace`, `ShellUnavailable`, `SpawnFailed`, `InvalidCwd`, `PermissionDenied`, `WriteFailed`, `ResizeFailed`, `ProcessFailed`, `TerminationFailed`, `ProtocolError`, `StaleGeneration`, `OutputOverflow`, `SubscriberFailed`, `TransportFailed`, `Unknown` (internal, or not in this list). The four before `Unknown` came with TERMINAL-02: a stale request or acknowledgement is `StaleGeneration` (it was `InvalidSession`).
- **Wire forms.** Commands reject with `"Cause: message"`, the Local Git convention; events carry the object.
- **Messages are one line and fit to show.**
  - The native side describes an OS failure by what it was doing and the kind of failure (`TerminalError::from_io`), never the OS's own text.
  - The renderer turns any failure it does not recognise into `Unknown`, with a generic message; the raw text is kept in `detail` for logs only.

### Output pipeline (TERMINAL-02)

`src-tauri/src/terminal_stream.rs`: one `OutputStream` per generation, between the reader and that generation's subscribers.

```text
PTY ─> reader ─push─> pending (bounded) ─pump─> sealed entries (shared, bounded)
                                                  ├─ subscriber A: cursor, window ─> its Channel ─> xterm.write
                                                  └─ subscriber B: cursor, window ─> its Channel ─> xterm.write
                        reader pauses <── queued ≥ ingress high, resumes ≤ ingress low
                        a window refills <── ack(generation, seq), cumulative, after xterm parsed it
```

- **The reader only appends.** It never serializes, never delivers, never waits on a subscriber -- only on the bound. While it waits, the PTY fills and the program writing to it blocks: that is the backpressure, and no byte is dropped to keep up.
- **One pump thread per generation** seals what is pending into numbered chunks, serializes each message once (shared by every subscriber), and sends to each subscriber whose window has room, outside the lock. It is the only sender, so each subscriber sees one ordered stream: `Running`, the output in `seq` order, `Exiting`, then exactly one end, after all the output. (Output read after the end was seen comes after `Exiting`, as the contract allows.)
- **Each subscriber is isolated.** It has its own channel (a Tauri `Channel`, created by the renderer and passed with `terminal_open`/`terminal_subscribe`), its own cursor into the shared entries, and its own in-flight window. Entries are kept only until every subscriber has been sent them.
- **Acknowledgements** come from the renderer once xterm has parsed a chunk (`term.write(bytes, callback)`). They are cumulative: a duplicate or an older one changes nothing, a late one after the stream ended is harmless, one for another generation is `StaleGeneration`, one beyond what was sent is `ProtocolError`. A transport has no backpressure of its own (`Channel::send` queues on the webview), so acknowledgements are the only signal of a consumer keeping up.
- **Generations** each have their own stream: a restart's new stream starts at `seq` 0, and an old stream's buffered output only ever goes to the old stream's subscribers.
- **Replay (TERMINAL-03)** is kept apart from this flow-control buffering: a bounded ring of recent output (see "Workspace Terminal Service" above). A subscriber attaching with replay is sent the ring, then continues live from exactly where it stops. A _lifecycle_ subscriber -- the TerminalService -- is sent no output and never holds the reader back.

**Limits** (`terminal_stream::LIMITS`):

| Limit                        | Value             | Why                                                                                                                                                                                                                               |
| ---------------------------- | ----------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Largest chunk (and batch)    | 64 KiB            | Matches the largest input request; xterm parses it well within a frame, and its message (~88 KiB base64) still crosses the transport in one piece.                                                                                |
| Reads per batch              | 32                | Many tiny writes (a progress bar) become one message.                                                                                                                                                                             |
| Batch latency                | 5 ms              | Typing echoes with no visible delay; a burst becomes a few messages. Windows timer resolution can stretch it to ~16 ms.                                                                                                           |
| Ingress high / low           | 1 MiB / 256 KiB   | The output one terminal may hold for its subscribers; the reader resumes with room for a burst.                                                                                                                                   |
| Subscriber window high / low | 512 KiB / 128 KiB | Output in one subscriber's transport and parser at once.                                                                                                                                                                          |
| Laggard timeout              | 5 s               | How long a subscriber behind another may keep the reader paused.                                                                                                                                                                  |
| Unresponsive timeout         | 30 s              | How long a subscriber with a full window may go without any acknowledgement. Long, so a slow or hidden view that is still acknowledging is never mistaken for a dead one.                                                         |
| Replay                       | 256 KiB           | Recent output kept per generation for a view that attaches later (TERMINAL-03): enough to redraw a screen and its recent scrollback, never a history. At most one subscriber window, so a replay never waits on acknowledgements. |

The PTY read itself is 8 KiB.

**Three regimes:**

- **Normal:** every byte reaches every subscriber.
- **Backpressured:** the reader is paused until subscribers acknowledge. Nothing is lost.
- **Overflow:** never a silent hole. Instead, a subscriber is detached with a `detached` message that says how far it got (`lastSeq`), and the session and the other subscribers go on. This happens in two cases:
  - A subscriber behind another keeps the reader paused past the laggard timeout (`OutputOverflow`).
  - A subscriber sends no acknowledgement at all past the unresponsive timeout (`SubscriberFailed`). This applies even to a sole subscriber, so a broken view cannot hold its terminal, and its end, for ever.

  A sole subscriber that is merely slow is never detached; it is simply backpressured. A channel whose window has gone is removed silently, as a normal end.

**Observability.** `terminal_stats(sessionId)` reports what the session's stream is doing, never its content:

- queued and peak queued bytes;
- the highest `seq`;
- whether it is backpressured;
- for each subscriber: its sent and acknowledged `seq`, its in-flight bytes, and whether it is throttled.

**Measured** (development machine, debug build):

| Run                            | Time  | Peak queued | Note                                                                 |
| ------------------------------ | ----- | ----------- | -------------------------------------------------------------------- |
| Pipeline, 50 MB                | 8.5 s | 1 MiB       | 848 chunks; every byte and `seq` checked                             |
| Pipeline, 10 MB, slow consumer | 1.6 s | 1 MiB       |                                                                      |
| Real shell, ~4.2 MB            | ~9 s  | ~6 KiB      | ConPTY is the bottleneck; commands answered in under 1 ms throughout |

`stress_50_mb` is `#[ignore]`d and runs with `cargo test -p yavin-ide --lib terminal_stream -- --ignored`.

### Module plan

| Module       | Scope                                                                                |
| ------------ | ------------------------------------------------------------------------------------ |
| TERMINAL-01  | Done: the native runtime on this contract (see "Native session runtime" above).      |
| TERMINAL-02  | Done: the output pipeline (see "Output pipeline (TERMINAL-02)" above).               |
| TERMINAL-03  | Done: the Workspace Terminal Service (see above).                                    |
| TERMINAL-04  | Done: the renderer as a view of the service (see "Renderer (TERMINAL-04)").          |
| TERMINAL-05  | Done: shells and profiles (see "Shells and profiles (TERMINAL-05)").                 |
| TERMINAL-05A | Done: shell integration, OSC 7 and OSC 133 (see "Shell integration (TERMINAL-05A)"). |
| TERMINAL-06  | Done: IDE integration (see "IDE integration (TERMINAL-06)").                         |
| TERMINAL-07  | Done: persistence and settings (see "Persistence and settings (TERMINAL-07)").       |
| TERMINAL-08  | Done: production gate (see "Production gate (TERMINAL-08)").                         |

Later modules are listed in the Terminal roadmap.

## Source Control panel

The panel (`components/layout/SourceControlPanel.tsx`) is a view of the workspace's Git registry; it holds no Git state of its own beyond view preferences. From the top:

```text
SOURCE CONTROL                                   ⋯   view options: which sections show
⎇ main ↓1 ↑2                            ›  [Sync]    BranchBar
  (open: filter · branch list · create · Fetch/Pull/Push · diverged Rebase/Merge · publish)
▾ CHANGES 6                        [▤][🌲][⟳][⋯]    group · list/tree · refresh · Changes actions
  Message (Ctrl+Enter to commit on "main")           CommitComposer
  [ ✓ Commit 3 staged            ][▾]  ☐ Amend ☐ Sign off
  ⚠ Merge in progress …  Abort · Skip · Continue     (only while one is)
  Filter changes                                     (more than 20 files)
  ▾ Conflicts / ▾ Staged / ▾ Unstaged                grouped (default), or one list
▸ GRAPH · ▸ STASHES (+ New Stash) · ▸ REPOSITORIES
```

| Piece                               | Owns                                                                                                     |
| ----------------------------------- | -------------------------------------------------------------------------------------------------------- |
| `components/git/BranchBar.tsx`      | the branch in view, incoming/outgoing, one Sync, the branch card (switch, create, delete, publish)       |
| `components/git/CommitComposer.tsx` | the message (per-repository draft), what the button says it will commit, Amend and Sign off              |
| `services/git/changeGroups.ts`      | which files are staged, unstaged, conflicted or discardable; grouping, filtering, which diff a row opens |
| `services/git/changeMenu.ts`        | a file's right-click menu, by the group it was clicked in; the `.gitignore` line it adds                 |
| `components/git/SectionHeader.tsx`  | the header every section shares (fold, count, actions shown on hover or focus)                           |

**Changes.** Grouped by default: **Conflicts** (resolved one at a time, Ours/Theirs), **Staged** and **Unstaged**. A partly staged file is in both, each row showing its own half: its letter (the index's or the working tree's), the diff it opens (`--cached` or not), and the direction of its checkbox (`Unstage …` in Staged, `Stage …` in Unstaged). "Show as One List" gives every file once, the checkbox saying how much of it is staged (mixed when partly). Either view can be a tree, sorted by name, path or status; the filter matches every word typed against the repo-relative path. Counts, Stage All, Discard All and the commit always cover every file, filtered or not, drawn or not (rows are drawn 500 at a time).

**Rows.** Click or Enter opens the diff; Space stages or unstages; Delete discards (with the same confirmation and recovery copy as the button); arrow keys move between rows; right-click, Shift+F10 or the context-menu key opens the file's menu -- Open Changes / Open File, Stage / Unstage, Discard, Accept Current or Incoming for a conflict, Add to .gitignore for an untracked file (appended through the guarded write, so it is undoable), Reveal in File Explorer, Copy Path, Copy Relative Path.

**Commit.** The button says what it will do: "Commit 3 staged", "Commit all 5" (nothing staged: every tracked change, `-a`), or "Amend last commit" (what is staged, possibly nothing: a new message; never `-a`). Sign off adds `-s`. The dropdown keeps every commit variant.

**Dialogs.** A dialog may open the next from its answer (pick a remote, then name the branch). Each request gets its own dialog element and clears only itself, so the first closing never takes the second with it.

**Untrusted folders (EXT-33 E0.1).** A repository's own configuration can make Git run programs while it only reads: `core.fsmonitor`, filters and diff drivers picked by `.gitattributes`, and hooks. `git_exec` therefore checks the repository root's Workspace Trust first (`trust::is_path_trusted`; an unreadable store is untrusted).

- **Untrusted folders read only.** Status, history, diffs, stashes, branches and refs work: `operation_scope`'s `Read` set, plus the read form of `symbolic-ref`. Anything that changes the repository, updates a ref or reaches the network is refused with `RESTRICTED_GIT` before the argv check.
- **Hardened.** Every untrusted operation, and Yavin's own bookkeeping in any folder -- including the background index check `operations::git_dirty` -- runs with fixed `-c` overrides from one shared definition (`ide_workspace::git_harden::HARDENING`: fsmonitor, hooks path, pager, editor, SSH, askpass, external diff, signature display, GPG and the SSH/X.509 signing programs, credential helper, `protocol.ext`, bare repositories, and `diff.ignoreSubmodules=all`).
- **Submodules and embedded repositories.** `diff.ignoreSubmodules=all` keeps a hardened status or diff from recursing into a submodule or a bare embedded `.git`, so an inner repository's own filters and diff drivers never run (EXT-33 E0.3 V1).
- **Drivers emptied by name.** Every filter and diff driver the configuration names is also emptied (`driver_overrides`/`git_harden::driver_overrides_from`), listed by a `git config` that runs nothing. A driver name `-c` cannot spell refuses the operation.
- **Ordering.** `git_exec` refuses an untrusted non-read operation before it records any crash/`GitClean` bookkeeping, so no refused write leaves an expectation a watcher batch would honour by running `git_dirty` against an untrusted repository (EXT-33 E0.3 V2).
- **Fail closed.** Reads take no optional locks. Patch paths, `stash show` included, pass `--no-ext-diff --no-textconv`; without them a hardened diff fails ("cannot spawn") rather than run a driver.
- **Trusted folders** run with their own configuration, as before (LFS filters, hooks, credential helpers).

## Local Git

Local Git is Yavin's own history for a workspace -- checkpoints, local commits, branches and restore, eventually "Undo AI Run" -- that works with or without real Git. It is **not Git**: it never reads or writes `.git`, never runs `git`, reads a project's `.gitignore` only as a file of patterns and nothing else of Git's, and nothing it stores ends up in the project. Real Git stays what the Source Control panel shows. Local Git never owns live document content either: DocumentService does, and Local Git only records snapshots of it.

LG-01 is the storage layer: the object store, the repository lifecycle and crash-safe persistence. LG-02 adds snapshots of the workspace -- on disk, and with unsaved documents applied -- and status against Local HEAD ("Snapshots and status" below). LG-03 adds checkpoints, commits, history, diffs and restore ("History, diff and restore" below). LG-04 adds the Local Index (staging), branches, tags and detached HEAD ("Staging, branches and tags" below). LG-05 adds reset, revert and stash ("Reset, revert and stash" below). Merge and everything that builds on it arrive in later phases (see "Not yet").

```text
renderer                                    native (src-tauri)
WorkspaceContext ──owns── LocalGitService ─── localgit_* ──> LocalGit (src/localgit.rs)
  (services/workspaces.ts)  (services/localgit)  handle        handles → stores (one per workspace key)
                                                                │
                                                        crates/ide-localgit (pure Rust, no Tauri)
                                                                │
                              <app_local_data_dir>/local-git/<key>/
                                workspace.json   identity, folders, settings (versioned)
                                repo.lock        single writer (OS file lock)
                                refs.json        HEAD + refs + revision (atomic replace)
                                logs/refs.log    reflog, append-only JSON lines
                                objects/seg-*.ylseg   immutable segments
                                tmp/             segments being written; swept by the writer
                                quarantine/      damaged files set aside; never deleted automatically
```

**Ownership.**

| Owner                                | Owns                                                                                                        |
| ------------------------------------ | ----------------------------------------------------------------------------------------------------------- |
| `crates/ide-localgit`                | the format: ids, objects, segments, refs, reflog, locking, recovery, verification. No Tauri, no processes   |
| `src-tauri/src/localgit.rs`          | the storage location, one open store per workspace key, handles, checking the workspace the window has open |
| `services/localgit/service.ts`       | one workspace's calls; refuses and drops everything once its context is no longer active                    |
| `WorkspaceContext` (`workspaces.ts`) | the service's lifetime: made with the context (folders, app only), closed by its disposal                   |
| DocumentService                      | document content -- unchanged; LG-01 does not read it                                                       |

**Storage and identity.** Stores live in Yavin's private data (`app_local_data_dir()/local-git/`), never in the project. A store's directory is `<slug>-<20 hex>`: the first folder's name, then `sha256("ylg-workspace\0" + WorkspaceId)`. The native side computes the `WorkspaceId` itself with the same rules as `resource.ts` (`resource_id_of`; a shared fixture, `services/localgit/workspaceIds.fixtures.json`, is run by both languages), so every spelling of a folder (`\\?\`, case, separators) is one store. `workspace.json` records the WorkspaceId, a `folderId` per folder, and settings (`maxBlobBytes`, 20 MiB). Opening a store whose WorkspaceId differs is refused (`WorkspaceMismatch`); missing metadata over existing data is `RecoveryRequired`; unreadable metadata is quarantined and refused; a newer format is `UnsupportedVersion`. None of these is ever repaired by rewriting.

**Objects.** An id is `sha256("ylg1 " + kind + " " + length + "\0" + payload)`, 64 lowercase hex characters. SHA-256 because AI writes arbitrary content and ids must not collide; stored bytes are re-hashed on every read.

- **Blob**: raw bytes, binary-safe, streamed in 64 KiB reads. A file over `maxBlobBytes` is hashed but not stored: its tree entry is marked unstored with its size, so a change is still detected, and reading it is `ContentUnavailable`.
- **Tree**: entries strictly sorted by name bytes; kind (file, directory, symlink), flags (executable, unstored, directory target, junction), name, id, and the size of an unstored file. Names are UTF-8, 1-255 bytes, never `.` or `..`, never containing `/` or NUL; anything else is refused, never converted. Case is preserved (a case-only rename is a change); empty directories are kept (the empty tree). Links are recorded, never followed. Unknown flags or kinds are corruption.
- **Root**: `folderId → tree`, sorted. Absolute paths never enter a hash.
- **Commit**: canonical text (decoding re-encodes and requires the same bytes): root, an optional disk root (when unsaved documents were applied), ordered parents, workspace, author, time (display only; order comes from parents), source (`human`, `ai`, `agent`, `automatic`, `recovery`, `checkpoint`), sorted `meta` and `metaobj` (object ids for later ChangeSets and AI provenance), then the message.

**Segments.** Objects are written into segment files, not one file per object (on NTFS with Defender a file per object makes a 100k-file first snapshot take minutes). A write transaction streams its new objects (already known ones are skipped) into one temp file in `tmp/`, then appends a sorted index and a trailer carrying the index's SHA-256, syncs, checks its own index, renames it into `objects/`, and only then makes the objects visible. Segments are never modified. On open each segment's index is read from its trailer; one that does not verify is moved (by the writer) to `quarantine/` and reported, and its objects are missing (reported where refs need them). Each entry has a codec byte; v1 stores raw bytes (compression is reserved for later).

**Refs and reflog.** `refs.json` holds HEAD (on a ref, possibly unborn, or detached), every ref and a monotonic `revision`, replaced atomically, so several refs and HEAD change together. `update_refs` is compare-and-swap: the caller's revision and every ref's expected old value must match (`StaleRevision`, `RefConflict`), and every new id must exist. The reflog line is appended and synced first, `refs.json` written second. Ref names start with `refs/`, are `/`-separated `[A-Za-z0-9._-]` segments, and cannot collide ignoring case (namespaces reserved for later: `refs/heads/`, `refs/tags/`, `refs/yavin/…`).

**Crash safety.** Every write step is either invisible until it completes or detected on the next open, and nothing is guessed:

| Interrupted after                     | On the next open                                                                                                                              |
| ------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| a temp segment was started or written | the writer removes it (`staleTempsRemoved`)                                                                                                   |
| a segment was renamed into place      | kept; its objects are unreachable until a later ref points at them (GC is later)                                                              |
| part of a reflog line                 | the torn tail is copied to `quarantine/`, cut off and reported (`tornReflog`)                                                                 |
| the reflog line, before `refs.json`   | refs stay as they were; the update is marked aborted in the reflog and reported (`interruptedRefUpdate`) -- **never completed automatically** |
| `refs.json`                           | the new state, complete                                                                                                                       |

A revision is never reused: the next one is past both `refs.json` and the reflog. A ref whose object is missing is reported (`danglingRef`), never rewritten. `verify(full)` re-reads and re-hashes every object and walks every ref's history. Fault injection (the `fault-injection` feature, tests only) crashes at each step; the tests reopen and require old-or-new refs and a clean verify.

**Locking.** `repo.lock` is an OS file lock. The first process to open a store is its writer; a second process (another Yavin instance on the same workspace) opens it **read-only**, sees the same history (reloaded on `info`), and every write it attempts is `ReadOnly`. Only the writer sweeps temps or repairs a torn reflog. The lock dies with its process, so a crashed writer never blocks the next one. Within one process, every handle for a workspace shares one open store.

**Workspace lifecycle.** The renderer's `LocalGitService` belongs to its `WorkspaceContext`: `localgit_open` must be asked with the folders the native side has open (`NotInWorkspace` otherwise) and gets a random handle. Every call checks the context before it goes and when it answers: a late answer from workspace A is dropped (`LocalGitClosedError`), never delivered to B; a store that finishes opening after its workspace went is handed straight back; A → B → A makes a new service with a new handle. The context's disposal closes its handle, and `enter_workspace` revokes every other workspace's handles natively; a store closes (releasing its lock) with its last handle. Commands take handles and ids, never paths; failures are `Code: message`.

**Performance** (release build, idle development machine, `cargo test -p ide-localgit --release --test scale -- --ignored`): 10k objects write in 0.16 s (one 16.6 MB segment; writing them again, all duplicates, 31 ms), reopen in 5 ms, read in 0.12 ms each, and a commit plus ref update (synced reflog line and `refs.json`) takes 51 ms; 100k objects write in 1.2 s (166 MB, one segment; duplicates 189 ms), reopen in 35 ms, read in 0.11 ms each, commit plus ref update 50 ms.

### Snapshots and status (LG-02)

```text
DocumentService ──(read only)── OverlayTracker ── LocalGitService ── localgit_put_overlays / _snapshot / _status
 (App.tsx attaches it to the     services/localgit/overlays.ts                    │
  workspace context: ctx.own)                                        SnapshotEngine (one per open store)
workspace watcher ── observe() (native, no renderer round trip) ──────────▶ dirty set, watcher health
                                                                             │
                                          scan.rs: walk + hash ──▶ disk root ──┬── status.rs ◀── Local HEAD
                                          overlays applied      ──▶ effective root┘   (index = HEAD)
```

**Local Git snapshot semantics are not Git ignore semantics.** A snapshot reads a project's `.gitignore` -- as a file of patterns, never through Git -- and nothing else of Git's: not `.git/info/exclude`, not `core.excludesFile`, not the global ignore file, not any configuration. A file Git ignores through one of _those_ is in Local Git's snapshot like any other, so what Local Git keeps never depends on how a checkout is configured. A source scan test forbids the code that could read them, and allows the name `.gitignore` in exactly one place: the constant `exclude.rs` declares.

**Disk root and effective root.** A snapshot has two roots. The **disk root** is exactly what is on disk. The **effective root** is the disk root with every unsaved named document applied: a dirty document's bytes replace its file, and a dirty document whose file was deleted puts it back. With no unsaved document they are the same object. Nothing is written to the project to take either; DocumentService is read, never changed, and nothing saves.

| Disk                  | Editor            | Disk root  | Effective root   |
| --------------------- | ----------------- | ---------- | ---------------- |
| `foo.ts` = version 10 | clean             | version 10 | version 10       |
| `foo.ts` = version 10 | dirty, version 11 | version 10 | version 11       |
| `foo.ts` deleted      | open, dirty       | absent     | the unsaved text |

**What is recorded.** Regular files (as blobs), directories -- empty ones included -- and links. A **link** (a symbolic link or a Windows junction, told apart by its reparse tag) is recorded as its target text and **never followed**: nothing behind it is read, so a loop, a broken link or a link out of the workspace is harmless. Names are kept exactly (case, Unicode). Anything a tree cannot hold exactly -- a name that is not UTF-8 or is longer than 255 bytes, a FIFO, socket or device -- is left out and reported as a problem, never converted. Only the workspace's folders are walked, and nothing is written inside them.

**Exclusions** (`crates/ide-localgit/src/exclude.rs`), in order, the first that decides wins:

1. `.git` -- a directory or a worktree's gitfile, at any depth, in any case -- always. Nothing re-includes it.
2. `.yavinignore` files, the deepest directory's first; within one file the last matching line decides. Gitignore _syntax_ (`*`, `**`, a trailing `/` for directories, a leading `/` to anchor, `!` to re-include). A directory left out is not entered, so nothing below it can be re-included. An invalid line is reported with its line number and skipped. This is the user's own file for this workspace, so it is the layer that may re-include what the layers below leave out.
3. `.env` and `.env.*`: secrets. A `.gitignore` cannot negate them back in -- a project's own file, which may come from a template or a clone, must not be able to pull a secret into history. A `.yavinignore` still can, being written deliberately for this workspace: that is the one documented exception.
4. `.gitignore` files, the deepest directory's first, read exactly as `.yavinignore` is -- as a file of patterns, never through Git. A project already names its build output there, and naming it a second time is work the user should not have to do.
5. The built-in list, lowest precedence (a `!node_modules/` in either ignore file brings it back): `node_modules/`, `__pycache__/`, `.venv/`, `.gradle/`, `.DS_Store`, `Thumbs.db`, and the **anchored** names `target/`, `.next/`, `.nuxt/`, `.turbo/`, which apply only where the project marker that makes them build output -- a `Cargo.toml` for `target`, a `package.json` for the others -- sits beside them. A `target` directory holding someone's sources is recorded. `dist/`, `build/`, `out/` and `obj/` are not in the list at all: an ignore file decides them.

Patterns fold letter case where the filesystem does (Windows, macOS) and not where it does not, because `Node_Modules` and `node_modules` are one directory there and a rule that missed it would leave the snapshot carrying what the rule exists to leave out. An unsaved document inside a left-out place (or `.git`) is refused as an overlay, and reported.

**Large files.** A file over `maxBlobBytes` (20 MiB; exactly 20 MiB is still stored) is streamed through SHA-256 -- never held in memory -- and recorded as an _unstored_ entry with its id and size. Its id is its content's own, so status still sees it unchanged, modified, deleted, added or renamed; its content is not in the store (reading it is `ContentUnavailable`, and restoring it, from LG-03, will say so). "Unstored" is never "missing": the file is in the tree.

**Reading a file safely.** Metadata, then the bytes, then metadata again: the file is accepted only if size, modification time and (Windows) creation time or (Unix) inode and change time are unchanged and exactly `size` bytes were read. Otherwise it is read once more, and if it changed again it is `unstable`. A file that disappears meanwhile is absent. A file that is unstable or cannot be read (locked, no permission) is **carried forward** -- its entry from the previous scan (or HEAD) kept, never recorded as deleted -- and reported; with nothing to carry forward it is left out and reported. An unreadable directory is carried forward the same way. Executable bits come from the file on Unix; Windows has none, so the previous entry's is kept (as Git's `core.fileMode=false`).

**The scan cache** (`cache/scan-<folderId>.bin` in the store, checksummed) remembers each file's metadata and id so a scan need not hash it again. It is used only when the metadata is exactly what was recorded **and** the file was last modified more than 3 s before the scan that recorded it (a "racy" file, modified around a scan, could change again without its time changing -- it is always hashed). A damaged cache is ignored; an empty one only costs time. A `verify` scan ignores it entirely.

**Full and incremental.** A Full scan lists every directory and stats every file (hashing only what the cache cannot vouch for); it is always authoritative. An incremental scan lists only the directories the watcher reported changes in, scans a rescan scope (dropped or overflowing events) as if new, and takes every other directory's tree from the previous scan without opening it. The watcher is an optimisation, never the source of truth. A scan is **Full** when:

| Rule                                                                                                                                                                 | Why                                                                        |
| -------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------- |
| first scan since the store opened, or after a scan failed or was cancelled                                                                                           | nothing to build on (the changes that scan took from the watcher are gone) |
| the watcher is failed, has not reported, or reported another generation than the one watching when the previous scan started; or events came from another generation | events may have been missed                                                |
| every 20th snapshot, or 10 minutes since the last Full                                                                                                               | the periodic safety rescan (a change the watcher never reported is found)  |
| a `.yavinignore` changed                                                                                                                                             | the rules for everything below it may have                                 |
| the snapshot is persisted                                                                                                                                            | a persisted snapshot never builds on an ephemeral one                      |
| the caller asked for `full` or `verify`                                                                                                                              |                                                                            |

The watcher's batches reach Local Git natively (`LocalGit::observe`, from `watch_workspace`), never through the renderer; they never wait for a scan, and events arriving during one are kept for the next. The watcher reports a change up to about a second after it happens, so an incremental snapshot can miss a change made in that last second -- one reason persisted snapshots are Full.

**Ephemeral and persisted.** A snapshot for status is ephemeral: hashed, its trees computed in memory, nothing written. A persisted snapshot writes every blob, tree, both roots and the overlay set in one transaction -- published atomically, or not at all. LG-02 creates no commit, checkpoint or ref: a persisted snapshot is what LG-03's checkpoints and commits will refer to.

**Overlays.** The renderer's `OverlayTracker` (`services/localgit/overlays.ts`), attached to the workspace's `LocalGitService` by the window through the workspace context, takes part documents that are named files (`source: disk`), inside the workspace's folders, with unsaved changes -- including one whose file was deleted. Never proposed (AI) documents, never documents outside the workspace; untitled documents only in recovery snapshots that ask for them (they have no path, so they are in the overlay set but in no tree). An overlay's bytes are what saving would write: DocumentService's own `encode` (its UTF-8 or UTF-8 with BOM, its LF or CRLF), computed once per document version. The service sends each version to the handle's native pool once (`localgit_put_overlays`); a snapshot names the versions it uses and the pool forgets the rest (a version the pool no longer has is `OverlayMissing`, and the service sends everything again, once). The native side places each overlay in its folder by `ResourceId` and refuses one outside the workspace or in a left-out place.

The **overlay set** is a canonical text blob, referenced by the snapshot:

```text
ylg-overlays 1
doc <folderId> <path> <blob> <encoding> <lineEnding> <version>
untitled <id> <blob> <encoding> <lineEnding> <version>
```

sorted, with fields `%XX`-escaped as commit headers are, so the same overlays always give the same id.

**Status** (`status.rs`) compares, per path, Local HEAD with the disk root (**disk**: what is saved) and with the effective root (**effective**: what the user has), and says for each unsaved document how it relates to the disk (`differsFromDisk`, `equalsDisk`, `openDeletedOnDisk`) and whether it equals HEAD. The index is HEAD until staging exists (LG-04), and says so (`index: "head"`). Changes are `added`, `modified` (content, executable bit or link kind), `deleted`, `typeChanged` (file, directory and link turned into one another; a directory's own files are then listed as added or deleted beneath it) and `renamed` (exactly the same content gone from one path and present at another, paired deterministically in path order; unstored files take part by their hash; a case-only rename is a rename). There is no similarity-based rename detection. With no commit yet, everything is added. It is Yavin's own typed model, not `git status` output, and is cut at a limit (5000 by default) with the total and `truncated`.

**Jobs, cancellation and progress.** A snapshot or status is a job of a handle with its own id. A newer status cancels the status in flight; `localgit_cancel` cancels any job; closing or revoking a handle (leaving the workspace) cancels all of its jobs, and a job's result is delivered only if its handle is still open and it was not cancelled -- otherwise `HandleClosed` or `Cancelled`, and the renderer drops a late answer anyway (`LocalGitClosedError`). One snapshot runs at a time per store; persisted ones cannot corrupt each other. Progress (`localgit-progress`: phase, files, directories, bytes hashed, the previous scan's file count as an estimate) is throttled to 10 a second and plays no part in correctness.

**Multi-root.** Every structure is per folder: a root maps folder ids to trees, paths are folder-relative, and two folders' `foo.ts` never meet. The window opens one folder today.

**Performance** (release, idle development machine, `cargo test -p ide-localgit --release --test snapshot_scale -- --ignored --nocapture --test-threads=1`; small source files in 10,000 directories):

|                                         | 10k files              | 100k files               | Plan budget     |
| --------------------------------------- | ---------------------- | ------------------------ | --------------- |
| first persisted snapshot                | 1.64 s                 | 10.7 s                   | 3 s / 30 s      |
| Full walk, nothing changed (warm cache) | 0.59 s                 | 1.14 s                   | 100k < 2.5 s    |
| incremental, 10 files changed           | 44 ms                  | 38 ms                    | 100k < 150 ms   |
| status (incremental / Full)             | 16 ms / 0.55 s         | 9 ms / 1.03 s            | warm 100k < 3 s |
| store after the first snapshot          | 20,113 objects, 4.4 MB | 110,113 objects, 35.2 MB |                 |
| peak memory (process)                   |                        | 85 MB                    | < 250 MB        |

### History, diff and restore (LG-03)

**Local Git never owns live document content, and never writes into a project.** Checkpoints and commits record what LG-02 snapshots saw; diffs read the store (and, for the workspace side, the snapshot's own bytes); a restore is _planned_ by Local Git and _carried out_ by the file-operation layer (Module 03, recorded by Module 04), and the window's documents are reconciled through DocumentService's public API.

```text
checkpoint:  LG-02 snapshot (persisted, incremental when warm) ──▶ commit object (source checkpoint, parent HEAD) ──▶ refs/yavin/checkpoint
commit:      LG-02 snapshot (persisted, Full) ─┐
             or a checkpoint's roots as they are ┴▶ commit object (source human, parent HEAD) ──▶ HEAD (refs/heads/main) moves
restore:     snapshot (Full, persisted) ─▶ plan (crate: ops + conflicts) ─▶ recovery checkpoint ─▶ execute (app: one M03 operation, M04 intent) ─▶ verify (Full snapshot) ─▶ window reconciles documents
```

**Checkpoint and commit.** A _checkpoint_ captures the workspace -- its effective root, so unsaved documents are in it, with the disk root and the overlay set beside it -- as a commit object of source `checkpoint` whose parent is HEAD. It moves only `refs/yavin/checkpoint`: durable, listed (that ref's reflog is the list of every checkpoint), but not history. A _commit_ is history: a commit object of source `human` on top of HEAD, after which HEAD moves to it. A commit is made from a fresh persisted snapshot, or from a checkpoint -- taking its roots as they are, with no scan and no hashing, so the same tree is never stored twice (objects are content-addressed; the same metadata gives the same commit id). A restore takes a checkpoint of source `recovery` first, so what it replaced can be restored in turn. A checkpoint from a warm engine is an incremental persisted snapshot: a directory the watcher did not report is reused only if its tree is already in the store (and, like any incremental snapshot, it can miss a change made within the watcher's latency); a commit's snapshot is always Full.

**The commit object** is LG-01's canonical commit: root (the effective root), `disk-root` when unsaved documents made it differ, parents, workspace, author (name and id), time (milliseconds and minutes east of UTC, for display), source, `meta snapshot 1`, `metaobj overlays <id>` when there was an overlay set, and the message (not empty, no NUL, at most 64 KiB).

**HEAD.** Until branches exist (LG-04) history is one line. HEAD names `refs/heads/main`, unborn until the first commit; each commit's first parent is the HEAD it was made on. HEAD moves by LG-01's compare-and-swap with the reflog written first, after the commit object is published (synced, renamed into place): after a crash HEAD is the old commit or the new one, both complete, and an interrupted move is reported and never finished on its own (crash-tested at every durable boundary).

**History** is a walk along first parents from HEAD (or a cursor), newest first, deterministic (order comes from parents, never from times), in pages (`limit`, `next`). A commit that cannot be read ends the page with the reason (`MissingObject`, `CorruptObject`), never skipped. Each item has the id, a 12-character short id, message and summary, time, author, parents, source and roots. A commit's tree can be listed directory by directory, with sizes (from the segment index, nothing read), link kinds, empty directories and unstored large files as such.

**Diff** (`diff.rs`) compares commit to commit, or a commit (HEAD by default) to the workspace as the user has it -- an ephemeral LG-02 snapshot with the unsaved documents, never a second scanner, and nothing saved. Which paths changed comes from status's tree comparison (equal subtrees skipped, so identical commits cost nothing; added, deleted, modified, type-changed, and exact-content renames paired deterministically). Each file gets a line diff in structured hunks (`oldStart`, `oldLines`, `newStart`, `newLines`, lines of `context`/`addition`/`deletion` with their line numbers; a Myers diff, three lines of context), suited to Monaco's diff editor later. There is none for a binary side (a NUL in the first 8 KiB, or not UTF-8), for content that is unavailable -- `notStored` (over the limit when recorded: **its historical content is never read from disk in its place**), `missing`, `changedOnDisk` (a workspace file that changed after the snapshot) -- or beyond the size (2 MiB a file) and total (32 MiB) budgets.

**Restore** makes the workspace match a commit: all of it, or one path. It never goes _scan, change, discover more_:

1. **Snapshot** (Full, persisted) with the unsaved documents.
2. **Plan** (`restore.rs`, in the crate, writing nothing): the ordered operations -- removals deepest first, then folders shallowest first, then files and links -- each naming the state the plan saw at its path; and every conflict.
3. **Refuse** if there is any conflict, before anything is touched:

| Conflict                                                          | Meaning                                                                                                        |
| ----------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- |
| `dirtyDocumentWouldBeOverwritten` / `dirtyDocumentWouldBeDeleted` | a document with unsaved changes would lose them (default policy `refuseIfDirty`)                               |
| `historicalContentUnavailable`                                    | the commit's content was never stored (over 20 MiB) or is missing -- the whole restore fails before any change |
| `currentContentNotStored`                                         | a file over 20 MiB would be replaced or removed, and no checkpoint can keep it                                 |
| `currentStateUnknown`                                             | the snapshot could not read a path in scope                                                                    |
| `caseOnlyRename`                                                  | the disk and the commit spell a name differently only in case (Windows)                                        |
| `pathBlocked`, `targetUnavailable`                                | a single-path restore needs a folder where a file is; the path or folder is not in the commit                  |
| `diskChangedSinceSnapshot`                                        | found at the last moment: a path no longer holds what the plan saw                                             |
| `wouldRemoveUntracked`                                            | a folder to remove holds something snapshots leave out (a nested `.git`, `node_modules`): never deleted        |
| `linkNotRestorable`                                               | this system cannot create the link (Windows symbolic links need Developer Mode)                                |

With policy `replaceDocument` -- the user's explicit choice, never the default -- the two document conflicts become document actions instead. 4. **Checkpoint** the workspace (source `recovery`), so the restore can be undone. 5. **Execute** (`src-tauri/src/localgit_restore.rs`): every path is checked again against what the plan saw, every folder on the way must be a real folder (never a link: nothing is written through a junction out of the workspace), and link creation is tried in a scratch folder -- any failure refuses, untouched. Then **one Module 03 operation** of kind `restore`, whose Module 04 intent records one effect per path (its state before and after: a file's exact bytes, a folder, a link, nothing) plus each file's temporary file. Each file is written beside itself and renamed into place (old bytes or new, never half); junctions are created with their reparse point, never by a process; links are removed as links. The last point of cancellation is before the intent is recorded; the command also checks there that its workspace is still the window's. 6. **Verify** with a Full snapshot: the disk tree (or the restored path) must equal the commit's. Otherwise the result is `verificationFailed`, never success. 7. **Reconcile documents** (the window, `OverlayTracker.reconcileRestore`): documents the user chose to replace are reloaded or closed with their edits discarded (`reload`/`close` with `discard`); every change is given to `applyResourceChanges`, so clean documents follow the disk; then each restored file's open document is confirmed to show the disk. A failure is reported (`succeeded: false`), never passed over.

A restore that fails partway (a disk error) reports how many operations were done and never claims success. A crash partway leaves the Module 04 record; the next start settles it as a whole -- `completed`, `notApplied`, or `partial` (reported in Recovery, nothing replayed or undone) -- as for any file operation. After a restore, status against the restored commit is clean for what was restored.

**Isolation and concurrency.** Every command goes through the workspace's handle; leaving the workspace revokes it, cancels its jobs and refuses their results (`HandleClosed`), and the window drops a late answer (`LocalGitClosedError`) before touching any document. A restore planned for workspace A only ever touches A's folders, and checks right before changing anything that A is still the window's workspace. Checkpoints, commits and restores of a store are serialized: a second while one runs is refused (`Busy`), never queued. Reads (history, diffs, trees) go on. A second Yavin process is read-only: it can read history and diff, and cannot checkpoint, commit or restore.

**Real Git** is untouched: no `git` is run, `.git` is never snapshotted, planned, written or removed (a folder holding one is never removed), and tests prove `.git` (every file's bytes and time), Git's HEAD, index and `git status` are unchanged by checkpoints, commits, diffs and restores -- restore changes the working tree, and Git sees exactly that.

**Performance** (release, idle development machine, `cargo test -p ide-localgit --release --test history_scale -- --ignored --nocapture --test-threads=1`):

|                                                            | 10k files | 100k files | Target                                     |
| ---------------------------------------------------------- | --------- | ---------- | ------------------------------------------ |
| first checkpoint (everything stored)                       | 1.73 s    | 10.6 s     |                                            |
| checkpoint after 3 changed files (incremental, warm)       | 130 ms    | 118 ms     | < 150 ms                                   |
| commit from that checkpoint (object + HEAD move)           | 56 ms     | 47 ms      | < 100 ms                                   |
| diff of identical commits                                  | 1.3 ms    | 1.3 ms     | near zero                                  |
| diff of commits 3 files apart, with line diffs             | 6.4 ms    | 8.4 ms     |                                            |
| restore plan for 10 changed files (Full snapshot included) | 0.58 s    | 1.14 s     | proportional to changes, plus the snapshot |

History over 10,000 commits: the first page of 100 in 24.5 ms; all 10,000, in pages of 500, in 1.26 s (0.13 ms a commit, each read and re-hashed). The commit and HEAD move are dominated by the reflog's and `refs.json`'s syncs to disk.

### Staging, branches and tags (LG-04)

**Local Git staging is not the real Git index, and Local Git branch and tag operations never modify real Git.** Nothing here reads or writes `.git/index`, `.git/HEAD`, `.git/refs` or any Git configuration; tests fingerprint every file under `.git` across staging, commits, branches, tags and switches.

```text
HEAD ─(staged: HEAD↔index)─▶ Local Index ─(unstaged: index↔working)─▶ working tree ─▶ unsaved documents
 refs/heads/<branch> (or detached)   refs/yavin/index                   LG-02 snapshot     DocumentService (read only)
```

**The Local Index** is the exact tree the next commit will have. It is a ref, `refs/yavin/index`, naming a commit whose root is the staged tree: HEAD's own commit when nothing is staged (no extra object), otherwise a small deterministic _index commit_ (source `automatic`, fixed author, time and message, parent HEAD), so the same staged tree always has the same id. No index ref means the index is HEAD's tree, empty before the first commit -- which is what every LG-01..03 store already has. Being a ref, every index change is LG-01's compare-and-swap with the reflog written first: the index is the old tree or the new one, never partly written, and a commit (branch + index) or a switch (HEAD + index) moves both in one step. Its trees point at the same immutable objects as everything else; nothing is copied.

**Staging** (`index.rs`):

| Operation     | Source                                                                                                       | What changes                                                                                                                                                  |
| ------------- | ------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| stage paths   | an LG-02 snapshot (persisted, incremental when warm), unsaved documents included, LG-02's exclusions applied | the index entries at those paths: new content, a deletion (the entry removed -- never a zero-byte file), a whole directory                                    |
| stage all     | the same snapshot                                                                                            | the index becomes the workspace's tree                                                                                                                        |
| unstage paths | HEAD (nothing when unborn)                                                                                   | the index entries at those paths become HEAD's; no scan                                                                                                       |
| unstage all   | HEAD                                                                                                         | the index becomes HEAD's tree (empty when unborn)                                                                                                             |
| stage hunks   | the index-to-workspace line diff (LG-03's `line_diff`)                                                       | the file's index text with the chosen hunks applied (`diff::apply_hunks`, which numbers hunks exactly as the diff does, and keeps every byte and line ending) |

Nothing is ever written to the working tree and no document is saved: a dirty document is staged from its bytes. Paths are grafted into the index's tree; folders on the way are made, and a folder a removal empties is pruned unless the source has it as an (empty) folder. A file over the storage limit is staged as it is recorded in snapshots and commits -- hashed, its size kept, content not stored -- and reported (`unstored`); it cannot be staged in parts (`contentUnavailableForStaging`). Partial staging is refused for binary files and deletions (`partialStagingUnsupported`), and when the file's diff is no longer the one the caller saw (`staleSelection`: the caller passes the index and working blob ids of its diff). Renames need nothing special: exact-content renames are paired by the status comparison, and staging both paths stages the rename.

**Files over the storage limit (20 MiB) are staged and committed as metadata-only entries.** LG-02 snapshots and LG-03 commits already record such a file as its content hash and size, with its content not stored; staging does the same, and does not store it just to stage it. So a large file can be staged, unstaged and committed like any other -- status sees it added, modified, deleted or renamed by its hash -- but its historical content is unavailable: a diff reports it `notStored` and shows no text, and a restore or switch that would need it refuses (`historicalContentUnavailable`) rather than invent it. Staging part of such a file is refused (`contentUnavailableForStaging`). The large-file storage policy itself is unchanged.

**Status** keeps LG-02's model and adds, per path, `staged` (HEAD against the index) and `unstaged` (the index against the workspace, unsaved documents included), their counts, the index root, and `index: "head" | "staged"`. HEAD=A, index=B, working=C gives `staged A→B` and `unstaged B→C`.

**Commits come from the index** (`history::commit_index`): the commit's tree is exactly what is staged, never the working tree, and HEAD (the branch, or HEAD itself when detached) and the index move to it together. After a commit HEAD equals the index and the working tree may still differ. With nothing staged (the index is HEAD's tree, or empty before the first commit) it is refused: `NothingToCommit` -- there are no empty commits. Checkpoints still capture the workspace and never touch the index; a commit made from a checkpoint (LG-03) moves the index only if nothing was staged, so staged work is never dropped.

**HEAD** is read in exactly one place, `branches::resolve_head`: `branch` (a name and its commit), `detached` (a commit), or `unborn` (a branch with no commit yet). History, commits, status, staging, branches, tags and switching all use it.

**Branches** are `refs/heads/<name>` and **tags** `refs/tags/<name>` (lightweight: a ref to a commit). Names: 1-100 bytes of `/`-separated segments of ASCII letters, digits, `.`, `_`, `-`; a segment does not start with `.` or `-`, end with `.` or `.lock`, or hold `..`; not `HEAD`. So no spaces, control characters, backslashes or traversal, and nothing that could be read as a path -- refs live in `refs.json`, never as files. A name cannot be both a branch and a folder of branches (`a` and `a/b`), and names differing only in case are refused.

- Creating one never moves HEAD (default start: HEAD's commit; `Unborn` before the first commit); an existing name is `AlreadyExists`, never replaced -- there is no forced tag or branch.
- Deleting a branch is refused for the current one (`CurrentBranch`) and for one whose commits no other branch, tag or HEAD reaches (`NotMerged`); unreachable objects are GC's (LG-09). A missing tag is `NotFound`.
- Listing gives each branch's commit, whether it is current, `merged` (in HEAD's history; null when the walk's bound was reached), and no upstream -- Local Git has no remotes.
- A tag never moves when branches do.

**Switching** (`switch.rs`) -- to a branch, or detached at a commit -- changes only what differs between HEAD and the target; local changes, untracked files and unsaved documents elsewhere are carried over. It is refused before anything changes, listing every reason: something is staged (`stagedChangeConflict` -- the index becomes the target's tree, and staged work is never dropped), a changing path holds neither HEAD's content nor the target's (`unstagedChangeWouldBeOverwritten`, which includes an untracked file in the way), a dirty document is on a changing path (`dirtyDocumentWouldBeOverwritten`/`Deleted`), or anything the restore planner refuses. Otherwise the disk goes to _desired_ = the current disk with the changed paths set to the target's, through LG-03's restore plan and executor -- one Module 03 operation recorded by Module 04, links never followed, nothing written through a link, verified by a Full snapshot -- and only then do HEAD and the index move, together, and only if the refs are still as the plan saw them (`StaleRevision` otherwise). A crash while the disk changes leaves HEAD where it was and the operation for recovery to settle; a switch run again finds already-switched paths holding the target's content and carries on. There is no forced switch. A detached HEAD's commits advance HEAD alone; the reflog records every move.

**Known limitation: refs scale with `refs.json`.** Every ref update -- a stage, a commit, a branch or tag created or deleted, a switch -- rewrites the whole `refs.json` (LG-01's atomic replace), so its cost grows with the number of refs: about 15-20 ms with a handful, 54 ms with 10,000 branches. Reading and listing stay fast (10,000 branches listed in 8 ms). The format is unchanged in LG-04; a structure whose updates do not rewrite every ref is deferred to LG-09.

**Isolation and concurrency.** Every operation goes through the workspace's handle; the switch checks, right before changing the disk, that its workspace is still the window's. Staging, unstaging, commits, branch and tag changes, switches, checkpoints and restores of a store are serialized: a second while one runs is `Busy`. A second Yavin process is read-only. A late answer is dropped by the window before any document is touched.

**Performance** (release, idle development machine, `cargo test -p ide-localgit --release --test staging_scale -- --ignored --nocapture --test-threads=1`):

|                                                | 10k files  | 100k files | Target                          |
| ---------------------------------------------- | ---------- | ---------- | ------------------------------- |
| stage one changed file (warm, incremental)     | 141 ms     | 133 ms     | < 150 ms                        |
| stage 100 changed files                        | 284 ms     | 680 ms*    | proportional                    |
| unstage one file                               | 82 ms      | 92 ms      | < 100 ms                        |
| create a branch / a tag                        | 14 / 12 ms | 18 / 18 ms | < 50 ms                         |
| switch plan, 10 paths (Full snapshot included) | 0.86 s     | 1.46 s     | proportional, plus the snapshot |
| HEAD + index move after a switch               | 12 ms      | 16 ms      |                                 |
| first stage all (every file stored)            | 3.3 s      | 20.7 s*    |                                 |

Listing 10,001 branches: 8.1 ms; creating one more among them: 54 ms (`refs.json` is rewritten whole, so ref updates grow with the number of refs). The 10k column is after staging learned to read the engine's in-memory trees instead of the store; the 100k column (*) was measured before that change, which only affects staging whole folders or many paths, so those two figures are pessimistic. A later run while other programs saturated the machine (a disk scanner, a game client) was several times slower and is not used.

**Load-sensitive tests (existing, unchanged).** Four tests from earlier modules bound real process timings, and failed during LG-04 validation only while other programs held the CPU at 100% (the whole `ide-workspace` suite then took 90.8 s instead of 6.9 s). On the otherwise idle machine they passed 10 of 10 alone and in three full-suite runs, far inside their bounds, which are correctness bounds and are kept:

| Test                                                                                | Bound                                           | Idle        |
| ----------------------------------------------------------------------------------- | ----------------------------------------------- | ----------- |
| `lsp_process::a_real_server_process_exchanges_framed_messages_and_reports_its_exit` | a language server answers within 10 s           | 0.19-0.28 s |
| `lsp_process::stopping_a_server_ends_it_and_a_broken_stream_ends_the_session`       | its exit is reported within 10 s                | 0.71-0.84 s |
| `process::a_genuinely_running_process_is_actually_killed_on_cancellation`           | a cancelled process is stopped within 5 s       | 0.36-0.41 s |
| `git::a_git_operation_cancelled_through_the_real_job_registry_is_actually_stopped`  | a cancelled Git operation is stopped within 5 s | 1.04-1.44 s |

### Reset, revert and stash (LG-05)

**Reset never silently destroys user changes. Stash is not a real Git stash and never touches `.git`. Revert creates new Local Git history; it never rewrites existing commits.** Nothing here runs `git` or reads its index, configuration, stash or refs; a real-Git test fingerprints `.git` across every operation below.

Every operation that changes the disk -- a hard reset, cleaning after a stash, applying a stash -- goes through one path (`transition.rs`): the current disk with a set of paths changed, planned by LG-03's restore planner, carried out by its executor as one Module 03 operation recorded by Module 04 (links never followed, nothing written through one), verified by a Full snapshot, and only then the refs moved. There is no second restore engine. Documents are reconciled afterwards through DocumentService's public API (the same `reconcileRestore` as restore and switch). Every mutation holds the store's mutation lock (`Busy` for a second one); a second Yavin process is read-only; a late answer from a workspace left is refused and dropped before any document is touched.

**Reset** (`reset.rs`) moves HEAD -- its branch, or HEAD itself when detached -- to a target (a commit, a branch's commit, or a tag's; no revision syntax).

| Mode  | HEAD   | Index                                                                      | Working tree                                | Disk changes  |
| ----- | ------ | -------------------------------------------------------------------------- | ------------------------------------------- | ------------- |
| soft  | target | unchanged (made explicit, since an index without its own ref follows HEAD) | unchanged                                   | none          |
| mixed | target | target's tree                                                              | unchanged (its differences become unstaged) | none          |
| hard  | target | target's tree                                                              | target's tree                               | yes, verified |

Soft and mixed are one atomic ref update each. A hard reset is planned from a Full snapshot and refused, with every conflict before anything changes, when it would destroy staged changes (`stagedChangeConflict`), local changes to tracked files or an untracked file where the target has one (`unstagedChangeWouldBeOverwritten`), or unsaved documents (`dirtyDocumentWouldBeOverwritten`/`Deleted`) -- unless the caller passes `allowDestructive`, the explicit, typed choice to lose exactly those. Untracked files the target does not have are never touched. A reset never stashes or checkpoints anything on its own. Every move is in the reflog (op `reset`, old and new values, time; the store is the workspace's); a crash leaves the old refs or the new ones, and a crash while a hard reset changes the disk leaves HEAD where it was and the operation for recovery to settle.

**Revert** (`revert.rs`) undoes commit T (against its first parent P; the empty state for a root commit) with a new commit on top of HEAD whose tree is HEAD's with every path T changed set back to P's entry. It works on the Local Index: nothing may be staged, the new commit is made from the result, and HEAD and the index move together in one step. The working tree is not touched -- its files keep what they had, so the undone difference shows as unstaged until restored. There is no merging (LG-06): a path is reverted only when HEAD still has exactly what T left there. Refused, with every reason, before anything changes: `stagedChangesPresent`, `changedSince` (a later commit changed the path; `binary` says whether it is a binary file), `workingTreeChanged`, `dirtyDocument`, and `historicalContentUnavailable` (P's content was never stored -- never reconstructed from disk or real Git). Its message defaults to `Revert "<summary>"` and a line naming T; a custom one is validated like any commit message.

**Stash** (`stash.rs`) is one commit object (source `automatic`) under its own ref, `refs/yavin/stash/<id>` (ids sort by time) -- never on a branch's history. Its root is the working tree as it was, unsaved documents included; `metaobj index` is the index's root; its parent is the base (HEAD when made); `meta` records the branch, whether untracked files are in it, and how many staged, unstaged and untracked paths it holds. Staged (base -> index) and unstaged (index -> working tree) changes are kept apart and come back apart: HEAD=A, index=B, working=C stashes and returns to exactly index B and working C. Untracked files are included only with `includeUntracked` (default off: they stay where they are); excluded paths, `.git` and proposed documents never are. Nothing is copied: the stash is made of the same objects as everything else.

- **Push**: plan from a Full snapshot (`NothingToStash` when there is nothing), then the stash's commit and ref, durably -- and only then is the workspace cleaned: the stashed paths back to HEAD's content (documents on them lose their unsaved text, which is in the stash), verified, and the index set to HEAD. If the stash cannot be made durable, nothing in the workspace changes; if the executor's last checks refuse the cleaning (nothing was touched), the stash is removed again; if cleaning fails partway, the stash stays -- it holds everything that was there.
- **Apply** puts the staged changes back into the index and the working tree's on disk. Refused, with every conflict before anything changes, when something is staged, when HEAD no longer has at a stashed path what the stash was made on (`stashBaseChanged` -- that would need a merge), when a stashed path holds local changes or an unsaved document, or when an untracked file it brings back is in the way (`untrackedFileCollision`). The stash is never modified.
- **Pop** is apply, and the stash's ref is removed in the same atomic step that sets the index -- after the disk was verified. A pop that fails, or crashes, leaves the stash.
- **List** is newest first, from the refs and the listed stashes' commits only (never the workspace), with the total. **Drop** removes the ref; objects stay for LG-09's GC.

Branch switching never stashes on its own: the workflow is explicit -- stash, switch, work, switch back, pop.

**Large files**: files over the storage limit are in a stash, a reset or a revert as they are everywhere -- hash and size only. A hard reset, a stash cleaning or an apply that would need their content refuses (`historicalContentUnavailable`, or `currentContentNotStored` when a large file would be replaced); a revert that would need it refuses the same way.

**Performance** (release, 10,000 files, `cargo test -p ide-localgit --release --test lg05_scale -- --ignored --nocapture --test-threads=1`): soft reset 12.7 ms, mixed reset 12.3 ms (targets 50 and 100 ms); revert of a 10-path commit 596 ms and a 10-path stash plan 671 ms, both including the Full snapshot they need; recording a stash 38.5 ms; listing 100 of 10,000 stashes 40.5 ms (target 50 ms); dropping one of 10,000 60.6 ms -- over the 50 ms target because every ref update rewrites the whole `refs.json` (the known limitation above, deferred to LG-09).

**Not yet** (later phases): merge and cherry-pick (LG-06, below; rebase is not planned); AI checkpoints and Undo AI Run (LG-07); any UI (LG-08); comparison with real Git, GC, compaction, compression, a recovery UI, and ref storage whose updates do not rewrite every ref (LG-09).

### Merge and cherry-pick (LG-06)

**A merge never overwrites what it cannot account for, and never completes by itself. Conflicts are explicit, durable records -- never inferred from a file's content -- and are resolved only by an explicit choice.** Nothing here runs `git` or reads `.git`; a real-Git test fingerprints `.git`, the real index, HEAD, branches and `git status` across a conflicted merge, its resolution and continue, a cherry-pick and an abort. Rebase is not part of Local Git.

**Merge** (`merge.rs`) of a target T (a commit, a branch's commit or a tag's) into HEAD H:

| Case                                             | Result                                                                                                                                                     |
| ------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| T is H or an ancestor of it                      | _up to date_: no disk, index, ref or reflog change at all                                                                                                  |
| H is an ancestor of T, or there is no commit yet | _fast-forward_: the disk goes to T on the paths that differ, then HEAD (its branch, or HEAD itself when detached) and the index move to T; no merge commit |
| otherwise                                        | a _three-way merge_ of BASE, OURS (H) and THEIRS (T): conflict-free, a merge commit with parents H then T; with conflicts, stopped for resolution          |
| no common ancestor                               | refused (`UnrelatedHistories`)                                                                                                                             |

The **merge base** is the best common ancestor: the common ancestors nearest to T that no other common ancestor reaches. With several (criss-cross histories) the one nearest to T is used and the plan says how many others there were (`otherBases`); there is no recursive merge of bases.

**The tree merge** goes folder by folder, and down a tree only where both sides changed something -- equal subtrees are taken whole, so a merge costs what differs, not what exists. For each path: equal sides are taken; a side equal to BASE takes the other; otherwise both changed it:

| Both sides                                                                          | Result                                                                                                                                                                                                                                                                                                                                                      |
| ----------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| text files                                                                          | line-merged on LG-03's Myers diff (`merge3.rs`): changes that overlap or touch (no unchanged base line between) conflict, others combine; the same change on both sides is taken once. Conflicting: `modifyModify`, or `addAdd` with no base; the working file gets `<<<<<<< HEAD (<branch>)` / `=======` / `>>>>>>> <target>` markers in ours' line ending |
| binary (a NUL in the first 8 KiB, or not UTF-8), not stored, missing, or over 8 MiB | a conflict with no markers (`binary`, or `unavailable`: `notStored`, `missing`, `tooLarge`); the working file keeps ours                                                                                                                                                                                                                                    |
| ours deleted, theirs changed                                                        | `deleteModify`: the working tree gets theirs, to look at                                                                                                                                                                                                                                                                                                    |
| ours changed, theirs deleted                                                        | `modifyDelete`: ours is kept                                                                                                                                                                                                                                                                                                                                |
| a folder against a file or link                                                     | `directoryFile`: ours kept                                                                                                                                                                                                                                                                                                                                  |
| a file against a link                                                               | `typeChange`: ours kept                                                                                                                                                                                                                                                                                                                                     |
| both folders (or one deleted)                                                       | merged inside, path by path                                                                                                                                                                                                                                                                                                                                 |

Executable bits merge three-way. An **exact rename** on one side (LG-02's rename pairing: the same content at a new path) with a change on the other side carries the change to the new path; other rename combinations are merged path by path (a file renamed to two different names on the two sides ends up under both -- nothing is lost, and it is not reported as a conflict).

**Cherry-pick** of commit C is the same merge with BASE = C's parent (the empty state for a root commit), OURS = HEAD and THEIRS = C: C's change, applied to HEAD. Conflict-free, it makes a _new_ commit on HEAD -- never C itself -- with C's message plus `(cherry picked from Local Git commit <id>)`, C's author, the picker's time, and `meta cherry-pick <C>` and `committer`. C is never changed. A merge commit is refused (`CherryPickMerge`); a change already in HEAD is `NothingToCommit`. One commit at a time: there is no sequence of picks (`OperationRequest` is where one would be added).

**Safety** is LG-04's switch's and LG-05's, checked from a Full, persisted snapshot with the unsaved documents, before anything changes -- every reason at once, as `RestoreConflict`s:

- anything staged (`stagedChangeConflict`);
- a path the merge changes on disk holding neither HEAD's entry nor the result: a local change (`unstagedChangeWouldBeOverwritten`) or an untracked file in the way (`untrackedFileCollision`);
- a document with unsaved changes on such a path (`dirtyDocumentWouldBeOverwritten`/`Deleted`) -- never saved, never replaced;
- two names in one folder of the result that differ only in letter case, on a case-insensitive disk (`caseOnlyRename`);
- everything the restore planner refuses: content that was never stored (`historicalContentUnavailable`), unreadable paths, a large file that would be replaced, and, at the last moment, the executor's own checks (links on the way, a disk changed since the plan).

Unrelated local work -- other changed files, untracked files, unsaved documents elsewhere -- is carried over untouched.

**The operation's state** (`operation.rs`) is durable: an object (a commit with source `automatic`, on no branch) whose `metaobj state` blob is the `OperationState` as JSON (versioned; a newer version is refused, never guessed at), and whose other `metaobj`s name every commit and root it refers to, so they stay reachable. The ref `refs/yavin/operation` names it. It records the kind (merge or cherry-pick), the phase, the branch and commit HEAD was at, THEIRS and BASE, the index ref and disk root before, the index and working-tree roots of the result, the commit to finish with (when conflict-free), the message, every **touched** path (what it held before, and everything the operation wrote there since), and every **conflict**: path, kind, base/ours/theirs entries, markers/binary/unavailable, and its **resolution** -- `unresolved`, `takeOurs`, `takeTheirs`, `deleted`, `manual` or `resolved` -- with the entry it resolved to. Every change of the state moves that ref in the same compare-and-swap as what changes with it.

```text
plan (Full snapshot) --refused--> nothing changed
  | begin: state recorded, phase applying            (ref step)
  v
disk changed: one Module 03 operation, Module 04 intent, verified
  |-- executor refused before touching anything --> state withdrawn
  |-- stopped partway / not verified --> state stays: applying (continue or abort)
  v
finish_apply (one ref step)
  |-- conflict-free: HEAD (branch, or detached HEAD) + index + state removed  -> done
  '-- conflicts: index = clean results + ours at conflicted paths, state phase conflicts
        |
   resolve (each: state records what it will write -> disk -> index + resolution, one step)
        |
   continue: all resolved, index holds every resolution, content present and free of
             markers -> commit from the index; HEAD + index + state removed, one step
   abort:    touched paths back to what they held -> verified -> index back + state
             removed, one step; HEAD never moved
```

**The index** during conflicts is LG-04's one index: every clean result staged, and ours at each conflicted path until it is resolved. The state -- not the index, not the file -- says what is unresolved; writing or saving a file resolves nothing. While an operation is in progress, HEAD and the index change only through it: commits, staging and unstaging, switching, resets, reverts, stash push and apply, and another merge or cherry-pick are refused (`OperationInProgress`); checkpoints and file restores, which move neither, are not.

**Resolving** (one conflict at a time; re-resolving is allowed until continue):

- `takeOurs`, `takeTheirs`, `delete` set the index **and the file on disk** (through the restore machinery, recorded first). Refused, untouched, when the file holds something the operation did not write there -- the user's edits -- or a document on it has unsaved changes, unless `policy` is `allowDestructive` (the explicit choice; unsaved documents are then replaced through DocumentService).
- `manual` stages the document's current text -- unsaved changes included, the disk untouched -- and `markResolved` the file as it is on disk (refused with `UnsavedDocument` while a document on it has unsaved changes, which would be left out). Both are refused while the content still holds conflict markers (`ConflictMarkers`) or is not stored.

**Continue** requires the state, every conflict resolved (`UnresolvedConflicts`), HEAD still where the operation began, the index holding every resolution, and every resolution's content present. It makes the merge commit (parents HEAD then THEIRS; the default message `Merge branch '<name>'`, or the caller's) or the cherry-pick's commit from the index, and moves HEAD, clears the index ref and removes the state in one step: until that step, the state stays, and continue can be retried. Continue after a stop while the disk was changing (phase `applying`) first takes the disk the rest of the way -- each touched path must hold what it held before or what the operation wrote, never anything else -- and then finishes as it would have.

**Abort** takes every touched path back to what it held before (each must hold that, or something the operation wrote; otherwise it is refused unless `allowDestructive`), verifies the disk, then sets the index back to what it was and removes the state in one step. It never creates a commit or moves HEAD, and never touches anything the operation did not.

**Crashes.** A crash before the state is recorded changes nothing. After it -- before the disk changes, partway through (Module 04 settles the file operation as completed, not applied, or partial -- never replayed), or after the disk changed but before the refs moved -- the store reopens with the operation in phase `applying` and HEAD where it was: nothing completes by itself, and continue or abort settles it, each accepting any mix of before and after on the touched paths. The ref steps themselves are LG-01's: old or new, never half. A crash during an abort's disk change leaves the state; aborting again finishes it. Tested at every boundary for merge and cherry-pick, both continued and aborted.

**Documents.** Merges read unsaved documents (they refuse over them) and never write them; the disk changes are reconciled afterwards through DocumentService's public API (`reconcileRestore`), as for restore, switch and reset -- conflict files written into open, clean documents reload them. A document is replaced only on the explicit `allowDestructive` of a resolve or an abort.

**Workspaces and processes.** Each step holds the store's mutation lock (`Busy` for a second); a second Yavin process has the store read-only and cannot record, resolve, continue or abort (`ReadOnly`, before anything changes). A step checks, right before the disk changes, that its handle is still open and its workspace still the window's (`NotInWorkspace`, `HandleClosed`): a merge planned in workspace A is refused once B is open, never touches B, and A's old handle stays refused when A is opened again as a new generation.

**API** (native commands, typed in `services/localgit/types.ts`, on the service for LG-08's UI): `localgit_merge` (target, message, dry run), `localgit_cherry_pick` (commit, dry run), `localgit_operation` (the state, with every conflict), `localgit_resolve` (path, resolution, policy), `localgit_continue` (message), `localgit_abort` (policy). Each answers an `OperationResult`: status (`planned`, `refused`, `completed`, `failed`, `verificationFailed`), outcome (`upToDate`, `fastForward`, `merged`, `conflicted`, `resolved`, `continued`, `aborted`), the plan (clean paths, conflicts, safety refusals), the disk change for the documents, the commit made, the state still in progress, and HEAD.

**Performance**: (release, `cargo test -p ide-localgit --release --test lg06_scale -- --ignored --nocapture --test-threads=1`; every plan includes the Full snapshot it needs, and 10 paths change on each side) 10,000 files: fast-forward plan 541 ms; clean merge plan 495 ms, record and finish 69 ms; a 10-conflict merge plan 492 ms, record and finish 98 ms; abort plan 433 ms, finish 21 ms; one resolve (snapshot included) 590 ms; continue 65 ms; cherry-pick plan 484 ms, record and finish 64 ms; peak working set 28.5 MB. 100,000 files: fast-forward plan 1.14 s; clean merge plan 1.04 s, record and finish 50 ms; conflicted merge plan 1.08 s, record and finish 77 ms; abort plan 1.04 s, finish 12 ms; one resolve 1.18 s; continue 58 ms; cherry-pick plan 949 ms, record and finish 57 ms; peak working set 89.9 MB. The tree merge itself costs what differs; the snapshot dominates. Each resolve takes a Full snapshot of its own.

**Known limitations**: one merge base when there are several (no recursive merge); rename detection is exact-content only, and rename/rename to two names is not reported as a conflict; no line merge for binary or non-UTF-8 text or files over 8 MiB (a conflict instead); no `ours`/`theirs` strategies or whitespace options; cherry-pick is one commit at a time and refuses merge commits; no rebase. `refs.json` is rewritten on every ref step (LG-01's layout; LG-09).

**Not yet** (later phases): AI checkpoints and Undo AI Run (LG-07, below); any UI (LG-08); comparison with real Git, GC, compaction, compression, a recovery UI, and ref storage whose updates do not rewrite every ref (LG-09).

### AI runs: checkpoints, provenance and Undo AI Run (LG-07)

**An AI never commits a human's work, and undoing an AI run never takes a human's work with it. Ownership is recorded, never guessed: whenever it cannot be shown, Local Git refuses.**

**Who owns what.** There is no AI Run Manager or ChangeSet module in Yavin yet (ChangeSets are Module 13). LG-07 is the Local Git side only, behind a contract those modules will use:

| Owner                  | Owns                                                                                                                                                          |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| AI run layer (to come) | running the AI, its tools and cancellation; the run's id; telling Local Git what happened (started, the AI changed these paths, validated, failed, cancelled) |
| ChangeSet (Module 13)  | the proposed changes and their review; its id and revision                                                                                                    |
| DocumentService        | document content, dirty state, open and proposed documents                                                                                                    |
| Local Git (`ai.rs`)    | the checkpoint, the run's provenance record, the attribution of changes, the AI commit, Undo AI Run                                                           |
| Module 03 / Module 04  | the undo's file operation, and its recovery                                                                                                                   |

Local Git stores **references**: the run's, task's and ChangeSet's ids (opaque strings, never interpreted), a ChangeSet revision, a model id only when the caller gives one -- never a copy of a ChangeSet, never an inferred provider.

**The record.** One per run, under `refs/yavin/ai/r<hash of the run id>`: a commit (source `automatic`, on no branch) whose `metaobj run` blob is the `AiRunRecord` as versioned JSON, and whose `metaobj checkpoint` and `metaobj commit` keep those reachable. It holds the run, task and ChangeSet ids, the workspace, the checkpoint, HEAD and its branch and the index's root at the checkpoint, the reason, start and end times, the status, the validation (passed, and the caller's reference), a note, the **AI changes** (each path with its entry at the checkpoint and after the AI), the **unattributed** paths (changed since the checkpoint, not by the AI), the AI commit, and an undo under way. Every change is one compare-and-swap of the refs -- together with HEAD and the index, for an AI commit or the undo of one.

**Lifecycle**, as the AI layer reports it -- Local Git never decides one:

```text
checkpoint -> checkpointed -> started -> running -> (changes recorded) -> changesDetected
   -> validated -> committed            failed / cancelled (from any of the active states)
   any state with changes -> undone
```

More changes after validation return the run to `changesDetected` and clear the validation. A run that was checkpointed or running and that no process in this Yavin started -- after a restart, or a crash -- is reported `interrupted`: never "succeeded", never rolled back, its changes left for the user.

**AI checkpoint.** Before the AI's first change, from a Full, persisted snapshot with the window's unsaved documents: a commit with source `ai` whose root is the workspace as the user has it, disk root the disk, `metaobj overlays` the unsaved documents, `metaobj index` the index's root, HEAD its parent, and `meta` the run, task, ChangeSet, reason and (if given) model -- and the run's record, in one ref step. HEAD, branches, the index and `refs/yavin/checkpoint` never move. It is LG-03's checkpoint object with the AI's provenance, from LG-02's snapshot engine; there is no other snapshot mechanism. If it cannot be made durable -- a read-only store, a workspace left, a full disk -- the call fails and the AI must not begin. A run id is checkpointed once.

**Attribution.** The AI owns exactly the paths the AI layer reports it changed (files or links; a folder is reported as its files). Each is recorded with its entry at the checkpoint (`before`; a path reported again keeps it) and as a fresh Full snapshot sees it (`after`). The caller may say what the AI wrote (a blob, or "deleted"): a workspace holding anything else is `AttributionAmbiguous`, and nothing is recorded. Everything else changed since the checkpoint is listed as unattributed. So a human's change before the run (in the checkpoint), during it on another path (unattributed), or after it on an AI path (`after` no longer matches) is never taken for the AI's.

**AI commit.** A commit on HEAD (source `ai`; `meta` the run, task, ChangeSet and its revision, checkpoint, validation and its reference, model only when given; `metaobj checkpoint`; message `AI: <reason>` or the caller's) whose tree is **HEAD's tree with only the AI's paths set to `after`** -- never the working tree, never the index. Refused with every reason (`AiRefusal`), nothing changed, when:

| Refusal                  | When                                                                                                                 |
| ------------------------ | -------------------------------------------------------------------------------------------------------------------- |
| `headMoved`              | HEAD is not where it was at the checkpoint (no silent rebase)                                                        |
| `staleChangeSet`         | the ChangeSet revision given is not the one recorded                                                                 |
| `humanChangedAiPath`     | the workspace no longer holds the AI's content at an AI path                                                         |
| `preexistingHumanChange` | at the checkpoint an AI path already held a human's change: committing the AI's content would commit the human's too |
| `stagedOnAiPath`         | something is staged at an AI path                                                                                    |
| `operationInProgress`    | a merge or cherry-pick is in progress                                                                                |
| `nothingToCommit`        | the AI changed nothing HEAD does not have                                                                            |

**The index** is preserved: it keeps every other entry -- a human's staged work stays staged -- and takes the commit's entries at the AI's paths; HEAD, the index and the record move in one step. Unstaged and untracked work and unsaved documents are untouched: the AI commit changes no file. A run is committed once; a crash leaves the commit made and recorded, or neither.

**Undo AI Run** takes out exactly the AI's changes -- never a reset to the checkpoint. Per AI path, from a Full snapshot with the unsaved documents:

| The path now holds                                                                             | Undo                                                                                                                                       |
| ---------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| its checkpoint content (or what an interrupted undo wrote)                                     | nothing                                                                                                                                    |
| the AI's content                                                                               | back to the checkpoint content (an AI-created file removed, an AI-deleted one restored)                                                    |
| a human's later edit, all three text                                                           | the three-way inverse (`merge3`, base = the AI's content): the human's edit kept, the AI's taken out -- or `undoConflict` where they touch |
| anything else (a human edited a file the AI created, recreated one it deleted, binary content) | `humanChangedAiPath`: refused                                                                                                              |
| an unsaved document whose text is not the AI's                                                 | `dirtyDocument`: refused -- never overwritten or saved                                                                                     |
| an unsaved document holding exactly the AI's text                                              | replaced through DocumentService (it is the AI's, not the user's)                                                                          |

The disk changes through LG-03's restore machinery: planned (`transition.rs`; content never stored refuses as `historicalContentUnavailable`), the targets recorded in the run's record, carried out as one Module 03 operation recorded by Module 04, verified, and only then the run marked undone. Documents are reconciled through DocumentService's public API afterwards. Paths the AI did not change -- every human change elsewhere, staged or not -- are never touched, and the index is not changed for an uncommitted run. Undoing a **committed** run also moves HEAD back to the commit's parent (the AI's paths in the index with it, everything else staged kept), only while HEAD is still that commit (`historyMovedOn` otherwise: history moved on, and a revert is the way); the commit stays in the record. Cancelled, failed, partial and interrupted runs undo the same way -- after a restart too.

**Crashes.** A checkpoint is there, durably with its record, or not at all. A crash during the AI's changes leaves the checkpoint, the record (running), and the partial changes, visible -- none rolled back. An AI commit is made with its record, or neither: committing again after a crash makes exactly one. An undo interrupted partway (Module 04 settles the file operation) leaves the run not undone, with its targets recorded; undoing again accepts any mix of before, AI and target on each path and finishes it. Ref steps are LG-01's: old or new, never completed by themselves.

**Workspaces and processes.** Every step that changes Local Git state for a run checks its handle is open and its workspace still the window's (`NotInWorkspace`, `HandleClosed`): a run's late steps after a switch never reach the next workspace, a run belongs to the workspace (and store) it was checkpointed in, and another workspace does not know it. Each step holds the store's mutation lock (`Busy`); a second Yavin process has the store read-only and cannot checkpoint (so its AI must not begin), record or undo.

**API** (native commands, typed in `services/localgit/types.ts`, on the service as `localGit.ai`): `localgit_ai_checkpoint`, `localgit_ai_run`, `localgit_ai_runs` (the AI history: newest first, each run with its task, checkpoint, ChangeSet, commit, status, validation, `interrupted` and `undoAvailable`), `localgit_ai_report` (`started`, `validated`, `failed`, `cancelled`), `localgit_ai_associate`, `localgit_ai_record_changes`, `localgit_ai_commit`, `localgit_ai_undo` (with a dry run). Paths are folder-relative and named by folder id, never absolute.

**Performance**: (release, `cargo test -p ide-localgit --release --test lg07_scale -- --ignored --nocapture --test-threads=1`; 10 AI-changed paths) 10,000 files: AI checkpoint 484 ms (its Full snapshot; +1.7 KiB stored when the workspace's content is already in the store -- objects are shared, a checkpoint adds its commit and record); ChangeSet association 38 ms; recording the AI's paths 627 ms (Full snapshot); AI commit 493 ms; undo plan 458 ms, finish 35 ms; the AI history of 1,000 runs (50 listed) 259 ms, one run 0.3 ms; peak working set 24.8 MB. 100,000 files: checkpoint 1.09 s, association 36 ms, recording 1.08 s, AI commit 1.12 s, undo plan 1.12 s, finish 45 ms, history 270 ms; peak working set 85.1 MB. Metadata steps (lifecycle, association, history) never scan the workspace.

**Known limitations**: attribution is only as good as what the AI layer reports (a path the AI changed and did not report is unattributed, and neither committed nor undone); recording changes, committing and undoing each take a Full snapshot; the three-way inverse is for text up to 8 MiB; an AI commit is refused, never rebased, when HEAD moved; undo of a committed run requires HEAD to still be its commit; the AI history reads every run record (fine for thousands; LG-09 may index it).

**Not yet** (later phases): any UI (LG-08); comparison with real Git, GC and retention (including of AI checkpoints and records), compaction, compression, a recovery UI, and ref storage whose updates do not rewrite every ref (LG-09).

### Local History UI (LG-08)

**Local History presents Local Git; it owns nothing.** Every fact on screen comes from the workspace's Local Git service (`services/localgit/service.ts`, over the `localgit_*` commands) as the service gives it, and every change goes through it -- which plans it, refuses it with its reasons, carries it out, verifies it and reconciles the documents. The panel orders no history, computes no diff, judges no safety and attributes no AI change.

```text
LocalHistoryPanel (components/localgit)          presentation.ts (pure labels, no decisions)
   │  head · history(cursor) · readCommit · diffCommits · diffWorkspace · restore(dryRun)
   │  branches · tags · operation · ai.history · ai.undo(dryRun) · stashList · continue/abort
   v
LocalGit service (one per workspace, its generation's handle) ──> localgit_* ──> ide-localgit
                                                         restore/undo ──> M03/M04 executor
   after a disk change: DocumentService reconcile (service) · Explorer/Source Control refresh (window)
```

**Where it lives.** An activity-bar entry, _Local History_, beside Source Control (which shows real Git and is unchanged). The window mounts the panel with the workspace's service, keyed by the workspace (the only `App.tsx` change), so a workspace switch unmounts it with everything it held.

**History.** The current HEAD (branch, detached, or no commit yet) and the history as Local Git orders it (newest first along first parents), a page of 100 at a time through the service's cursor -- the next page loads when the list is scrolled to its end, or on _Load older entries_; a history that ends early at an unreadable commit says so. The list is windowed: only the rows in view (and a few around) are in the DOM, however many are loaded. Each row shows the entry's kind, short id, summary, author, time, and the branches and tags at it. The kind comes from what is recorded -- `source` (`ai`, `checkpoint`, `recovery`, `automatic`) and the number of parents (a merge) -- never from a message or an id's shape. The filter narrows the loaded entries by message, id prefix, author or kind; it never scans the repository.

**Entry details** (`localgit_read_commit`): message, full id, refs, author and source, date, parents (each opens), and the provenance its metadata records -- cherry-picked from, merged, and for AI work the agent run, task, ChangeSet and revision, AI checkpoint, validation and model -- each only if present, and ids shown as the opaque strings they are. Changed files come from the backend's diff (added, modified, deleted, renamed with both paths, type changed; unavailable and binary marked), against the entry's parent or against the workspace.

**Diffs** open in the existing diff view in the editor area, read-only (no staging: it is not real Git): Local Git's own hunks, written as the unified text that view reads. Content Local Git does not have is never replaced by the file on disk: _"Historical content unavailable: the file was over Local Git's storage limit"_, a missing object, binary content, a file changed on disk since the snapshot, too large or over the diff budget -- each says so above the diff.

**Restore** (a whole entry, or one file) always shows the backend's dry-run plan first: files changed, added and deleted, documents whose unsaved changes would be discarded, and every refusal as the backend gives it (unsaved documents, local changes, untracked files in the way, blocked paths, content not stored, case-only renames, …) -- a refused plan cannot be confirmed. Only _Restore_ in the confirmation runs it (`refuseIfDirty`; Local Git takes a checkpoint first); the outcome is shown as reported, and the window refreshes the Explorer and Source Control.

**AI runs** (LG-07's records): status as recorded -- a run left checkpointed or running by a process that ended is _Interrupted_, never shown as done -- agent run, task, ChangeSet and revision, model (only if given), validation, note, the checkpoint and the AI commit (each opens in History), the AI's changes and the changes that were not the AI's. **Undo AI Run** is offered only when the backend says it is available; it shows the backend's dry run (what is taken out, whose later edits are kept, whether HEAD moves back for a committed run, and every refusal -- a person's edit on an AI file, overlapping edits, unsaved text, history moved on, a merge in progress, content not stored) and runs only on confirmation.

**Stashes** (LG-05): message, branch, base, time and the staged, unstaged and untracked counts. **A merge or cherry-pick in progress** (LG-06) is shown above the views with its conflicts and their resolutions; _Continue_ waits for every conflict, _Abort_ asks the backend.

**Errors** are shown by meaning, with the native message under _Details_: `Busy`, `ReadOnly` (the panel is marked read-only and offers no change), the workspace changed, an operation in progress, recovery required, damaged or missing objects, `NotFound`, and any other code by name. Empty states: no history yet, no AI runs, no stashes, no changes, no folder open.

**Workspaces.** The panel holds the service of the workspace it was mounted for; switching workspaces unmounts it, and every answer of an earlier one is dropped -- by the service (a closed workspace's results are refused) and by the panel's own generation check. Nothing of workspace A is ever shown in B.

**Keyboard and accessibility**: the history is a listbox (arrow keys move the selection, which opens its details); views are tabs; confirmations are modal dialogs that keep focus inside and close on Escape, returning focus; every control has a label, and kinds and states are written out, never shown by colour alone.

**A fix found by integration.** The Local Git service checked that its workspace was active before opening -- but `WorkspaceManager` makes a workspace's services _before_ marking it active, so in the window the service never opened. It now opens at once and checks the workspace when the answer arrives (a store opened for a workspace already gone is handed straight back, as before); a test makes the service in the manager's own order.

**Performance** (UI test with a scripted backend of 10,000 entries): first rows 30 ms after a refresh; nine more pages (1,000 entries loaded) 832 ms; 29 rows in the DOM; entry details 136 ms; a diff 140 ms.

**Known limitations**: the filter covers loaded entries only (the backend has no search); conflicts are shown but resolved through the API, not yet in this panel; stashes, branches and tags are shown, not managed here (Source Control and the API do that); a diff of one file asks the backend for the entry's whole diff; the panel's own test covers a workspace's results being dropped through the service, not a full A → B → A switch in the window.

**Not yet**: a UI for comparison, promotion and GC (LG-09 provides the backend, below).

### Real Git comparison, promotion, garbage collection and integrity (LG-09)

**Local Git and real Git stay separate systems, joined only by an explicit, read-mostly bridge.** Real Git owns `.git`, its index, branches, commits and remotes; Local Git owns its store. Nothing in `ide-localgit` runs a process or touches `.git` -- its source-scan test still holds. Real Git is read by the app, through its one hardened Git runner (`git::run_read_only`, with `GIT_OPTIONAL_LOCKS=0` so even `status` never refreshes the index), with five read-only commands: `rev-parse`, `symbolic-ref`, `ls-tree`, `ls-files`, `status`. Local Git never stages, commits, pushes, resets, checks out or changes a branch in real Git.

**Comparison** (`compare.rs`, `localgit_compare_git`) is by content. The two histories are separate object spaces (Local Git: SHA-256 over its own format; real Git: SHA-1 over its own), so ids are never matched: a Local commit's tree is compared with real Git's HEAD path by path. Exactly: Local content that the working tree holds unchanged, where real Git reports the path clean, is HEAD's without reading anything; otherwise the Local content's real Git blob id is computed (`gitblob.rs`, a SHA-1 checked against the standard vectors and `git hash-object`) and compared with the id real Git reports, mode included. Never timestamps.

| State                   | Meaning                                                                                                     |
| ----------------------- | ----------------------------------------------------------------------------------------------------------- |
| `same`                  | the same content and mode                                                                                   |
| `different`             | in both, with different content or mode                                                                     |
| `localOnly` / `gitOnly` | in one of them only                                                                                         |
| `unavailable`           | Local Git never stored the content (over the storage limit), so it cannot be decided -- never assumed equal |
| `notInLocalGit`         | real Git tracks it, Local Git's rules leave it out (`node_modules`, `.env`, `.yavinignore`)                 |

Each path also carries real Git's status there (clean, staged, modified, untracked, not tracked) and whether the working tree holds the Local content. The result names both HEADs and branches, says whether the trees are identical, and lists each side's staged paths. A workspace folder inside a repository compares only its own paths; a folder in no repository says so; no Local history makes everything `gitOnly`.

**Promotion** (`promote.rs`, `localgit_promote`) brings a Local commit's content into the working tree real Git works in -- the bridge in one direction, explicitly. It writes the working tree only, and only what differs from real Git's HEAD (create, modify, delete; paths Local Git leaves out are never touched), through LG-03's restore machinery: planned completely, refused with every reason before anything changes, carried out as one Module 03 operation recorded by Module 04 after a Local Git recovery checkpoint of the workspace, and verified. The result is ordinary working-tree changes for the user to review, stage and commit in Source Control: Local Git never stages, commits or pushes. Refused:

- where real Git reports the path staged or modified (`realGitChanged`, saying which) -- the user's work there is never overwritten;
- where an untracked or ignored file is in the way (`untrackedFileCollision`);
- where a document with unsaved changes would be overwritten; where Local Git never stored the content (`historicalContentUnavailable`); and everything else the restore planner refuses;
- when real Git changed since the plan: the plan records a fingerprint of real Git's state (HEAD, branch, the index's entries, status) and the app reads it again right before writing -- any difference refuses (`StaleRevision`), compare-and-apply.

A promotion interrupted partway is Module 04's to settle on the next start (never replayed or undone by guessing); the recovery checkpoint holds the working tree as it was, restorable from Local History; real Git's HEAD and index are untouched throughout.

**Garbage collection** (`gc.rs`, `localgit_gc_*`). _Roots_: every ref -- branches, tags, the index, the checkpoint ref, the merge or cherry-pick in progress, stashes, AI run records, and any ref kind added later, since all of `refs.json` is read -- a detached HEAD, and the objects the reflog names unless retention expires them. _Reachability_ follows commits to their roots, disk roots, parents and every `metaobj` (index roots, overlay sets, AI checkpoints and commits, operation states), roots to trees, trees to trees and blobs (files never stored are not looked for), over hash sets, once per object. An object reachable from a ref and absent is corruption: GC refuses to run. One reachable only from the reflog may be gone (expired history), which is not.

_Collection never deletes_:

```text
plan (reads only)  ->  run: refs revision and reflog unchanged, no unresolved GC, nothing missing
  journal "copying"   ->  every live object of each segment with garbage copied into one new segment
  journal "retiring"  ->  those old segments moved to quarantine/gc-<id>/, the store re-indexed
  every reachable object present?  no -> segments moved back, RecoveryRequired
  journal "done"      ->  purge (explicit, separate): quarantine/gc-* deleted
```

The journal (`gc/journal.json`) is written durably before each step. A GC interrupted anywhere leaves a consistent store -- every live object is in an old segment, the new one, or both, and duplicates are read as one -- reported on the next open (`interruptedGc`) and never finished by itself: GC and purge are refused until it is rolled back (its segments moved back; nothing lost). Damaged files set aside on open (`*.corrupt`, `*.torn`) are evidence and are never purged. GC holds the writer lock and the store's mutation lock; a second Yavin process is read-only and cannot collect or purge. A reader in another process whose segment was retired gets a read error and sees the store after a reload. GC of one workspace's store never reads or writes another's.

**Retention** (`RetentionPolicy`; by default nothing expires): reflog entries older than `reflogMaxAgeDays` stop keeping their objects, except each ref's newest `reflogKeepRecent` -- how old automatic and recovery checkpoints, abandoned states and deleted branches' history go; and with `aiFinishedMaxAgeDays`, records of AI runs that are finished with nothing left to undo (undone, or cancelled or failed with no changes) are removed first. Branches, tags, stashes, the index, an operation in progress and every AI run that may still be undone -- checkpointed, running, interrupted, with changes, committed -- are refs: never expired by age. The checkpoint list shows only checkpoints still in the store.

**Storage statistics** (`localgit_storage`): objects by kind, segments, bytes, refs, reflog records, AI runs, stashes, what waits in quarantine (GC's, and damaged files apart), the last GC's journal -- from the in-memory index, the refs and the reflog, without reading objects. The GC plan adds reachable and unreachable counts and bytes, segments to rewrite, roots by kind, expired entries.

**Integrity** (`localgit_integrity`): the store's own checks (dangling refs; with `full`, every object re-hashed and everything reachable walked), plus every record it keeps -- the reflog, the operation state, the AI run records, the GC journal -- and an interrupted GC, as structured findings, each with a suggested step for the user (`repair`). Nothing is repaired: no ref rewritten, no object recreated, no history deleted, no branch moved.

**Compression** stays deferred (the object format is unchanged): GC's copy-and-retire reclaims space without a new format; compression would need a versioned codec, migration and crash tests for little gain on source text.

**API** (native commands, typed in `services/localgit/types.ts`, on the service): `compareWithGit`, `promote` (with a dry run), `gcPlan`, `gcRun`, `gcRollBack`, `gcPurge`, `storage`, `integrity`. No UI is added: Local History (LG-08) stays as it is; these are the backend for it.

**Performance**: (release, `cargo test -p ide-localgit --release --test lg09_scale -- --ignored --nocapture --test-threads=1`) 10,000 files (22,174 objects): GC plan 1.3 s, run 62 ms, full integrity scan (every object re-hashed) 3.1 s, stats 4 ms, purge 11 ms, comparison with real Git 1.9 s, promotion plan 548 ms; peak working set 33 MB. 100,000 files (111,274 objects): GC plan 1.65 s, run 129 ms, full integrity 16.7 s, stats 5 ms, comparison 3.2 s, promotion plan 1.7 s; peak 186 MB. 1,000,000 objects (500,000 unreachable): reopen 0.7 s, GC plan (reachability over hash sets) 6.5 s, GC run (500,000 objects copied, one open file per segment, every object re-hashed) 12.3 s, quick integrity 16 ms, stats 146 ms; peak about 300 MB. (The 10k and 100k GC plans were measured before reads were batched per segment, which took the 1M plan from 43.5 s to 6.5 s and the run from 50 s to 12 s; they are upper bounds.) The full integrity scan re-hashes every object and is the expensive check; the quick one checks refs only.

**Known limitations**: rename detection across the bridge is by path (a rename is a delete and a create); comparison reads Local content to compute real Git ids where the working tree cannot vouch for it (bounded by what differs); a multi-folder workspace compares each folder with the repository it is in; promotion writes the working tree only -- staging and committing are the user's, in Source Control; a reader in another process sees a retired segment as a read error until it reloads; there is no UI yet for comparison, promotion or GC.

**Invariants**

1. Local Git never reads or writes the project's `.git`, never runs `git`, and never writes inside the project.
2. An object's id is the hash of its canonical bytes, checked on every read.
3. Refs are old or new after any crash, never a mixture; an interrupted update is reported, never completed.
4. Corrupt data is set aside and reported, never deleted or silently repaired.
5. One writer per store; everyone else reads.
6. A workspace's Local Git work never reaches another workspace.
7. A snapshot never writes to the project and never changes a document; the disk root is what is on disk, and the effective root differs from it only by unsaved documents.
8. What a snapshot records never depends on Git's ignore rules or configuration.
9. An incremental snapshot is an optimisation: it gives the Full answer, and anything uncertain makes the scan Full.
10. A file that could not be read reliably is carried forward or left out, and always reported -- never recorded as deleted, never recorded inconsistent.
11. HEAD only ever names a complete commit; a checkpoint never moves it.
12. A restore is planned completely, and refused on any conflict, before anything changes; unsaved documents are never overwritten or deleted unless the user chose to replace them.
13. A restore changes the disk only as one recorded file operation, never through a link, never removing what snapshots leave out; it is verified, never assumed.
14. Historical content that was never stored is never invented, read from disk in its place, or skipped silently.
15. Local Git staging is not the real Git index; branch, tag and HEAD operations never modify real Git.
16. The index is always a complete tree: HEAD's, or a published index commit's -- never partly written.
17. A commit is exactly the index. Staging never changes the working tree or a document; unstaging never changes either.
18. Creating a branch or a tag never moves HEAD; a tag never moves; nothing is replaced or deleted by force.
19. A switch never overwrites or deletes staged work, local changes or unsaved documents; HEAD moves only after the disk is verified.
20. Reset never silently destroys user changes: a hard reset refuses unless explicitly `allowDestructive`, and never touches untracked files the target does not have.
21. Revert creates new Local Git history; it never rewrites or moves existing commits.
22. Stash is not a real Git stash and never touches `.git`. A stash is durable before the workspace is cleaned, and a pop removes it only with its successful application.
23. A merge or cherry-pick never overwrites staged work, local changes, untracked files or unsaved documents, and never writes content Local Git does not have; it is refused before anything changes.
24. A merge's or cherry-pick's state is durable and explicit: conflicts are resolved only by an explicit choice, and an interrupted operation is continued or aborted by the user -- never completed by itself. HEAD moves only when it completes.
25. A cherry-pick makes a new commit and never changes the picked one; a merge never rewrites either parent.
26. An AI checkpoint is durable before the AI changes anything, and never moves HEAD, a branch or the index; if it cannot be made, the AI does not begin.
27. An AI commit holds exactly the AI's recorded changes, never a human's; staged human work stays staged. Ownership is never guessed: when it cannot be shown, the commit is refused.
28. Undo AI Run takes out only the AI's changes, never a human's work or unsaved text -- never a reset to the checkpoint -- and is refused rather than guess.
29. Local History presents Local Git and owns nothing: every fact comes from the Local Git service, every change goes through it after its dry run is shown, and every refusal is shown as the backend gave it.
30. Local Git never changes real Git: comparison reads it with read-only commands; promotion writes the working tree only, refuses over the user's real Git work or a real Git that changed since the plan, and never stages, commits or pushes.
31. GC deletes nothing reachable from any ref, and deletes nothing at all until an explicit purge; an interrupted GC leaves a consistent store and is rolled back, never finished by itself; corruption is reported, never repaired.

## Explorer provider platform

The Explorer is a projection of the filesystem, never a store of filesystem truth. `src/services/explorerProvider.ts` holds what has been listed; `src/services/explorerStore.ts` holds what the user did to the view; the existing tree view (`Sidebar`, `TreeRow`) renders the one and reads and writes the other.

```text
Filesystem ── list_workspace_files ──┐          ┌── resource-changes (Module 02)
                                     v          v
                        ExplorerProvider  (resource projection)
          typed nodes · ResourceId identity · per-folder state and generations
                     │ provider events                  │ projection()
                     v                                  v
      ExplorerStore (UI state)  ──── Set/setter ───>  Explorer view (virtualized rows)
```

| Owner                    | Owns                                                                                    |
| ------------------------ | --------------------------------------------------------------------------------------- |
| Filesystem (native side) | what is on disk                                                                         |
| Resource service         | identity (`ResourceUri`, `ResourceId`)                                                  |
| Explorer provider        | the hierarchy as listed: nodes, which folders are loaded, failures, capabilities, roots |
| Explorer store           | expansion, selection, anchor, focus                                                     |
| Explorer view            | rendering, virtualization, keyboard, menus, drag and drop, inline editing               |
| Documents, Git           | their own state; the Explorer only reads Git decorations                                |

**Nodes.** A typed union: `workspace` (a root), `directory`, `file`, and `error` (a failed listing, in place of the folder's children). A resource node's id is its Module 01 `ResourceId`, so it survives refreshes, re-renders, expansion and unrelated changes, and every spelling of a path is one node. Nodes carry their `ResourceUri`, the native spelling of the path, their parent's id and their metadata. No path normalization exists here beyond `resource.ts`.

**Provider API.** Snapshots are synchronous: `getRootNodes`, `getNode`, `getChildren`, `childrenState` (`unloaded`, `loading`, `loaded` or `failed`), `capabilities` and `projection`. Only listing is asynchronous: `loadChildren(id, signal)`, `refresh(ids?)` and `refreshAround(paths)`. `ExplorerProvider` is the contract; the filesystem provider is the one implementation. Capabilities (`canOpen`, `canCreateFile`, `canCreateDirectory`, `canRename`, `canDelete`, `canMove`, `canCopy`, `canRefresh`) come per node from the provider, so future virtual, remote or archive providers need no UI guessing.

**Events.** Provider-local and typed, with no global bus: `created`, `changed` (metadata), `deleted` (with its subtree), `renamed` (from and to, with the subtree), `childrenChanged`, `reset` (the roots changed) and `error`. The store and the window subscribe to their own provider.

**Watcher integration.** The window passes every accepted `resource-changes` batch, minus changes credited to Yavin's own operations (which re-list what they changed as they finish), to `applyResourceChanges`:

- A change shows only as an entry of its folder, so only the parent is re-listed, and only if loaded. It is found by id in constant time, with no tree walk.
- A change inside a folder that is not loaded costs nothing.
- A burst re-lists each touched folder once.
- A rename moves the known node, and its loaded subtree, to the new identity at once. Then both folders are re-listed to confirm.
- A `rescan` re-lists every loaded folder inside the scope, and the scope's parent.

**Reconciliation.** A listing is reconciled into its folder only:

- A child that is still there keeps its node object and its own loaded children.
- A changed child gets new metadata under the same id.
- A new child is added.
- A missing child is removed with its subtree.

Nothing outside the folder is touched. The projection is cached per node by a version that changes only for the node and its ancestors (O(depth)). A change in one folder therefore rebuilds that folder and the path to the root, and every other `FileNode` is the same object, so the view's memoized rows do not re-render. A refresh that finds nothing new returns the identical tree.

**Async loading, cancellation and generations.** Every listing request takes a new generation for its folder. An answer applies only if it is for the newest request, and only if the folder is still the same entry: not forgotten, not moved, not replaced by another workspace's folder of the same id. Otherwise it is dropped, so an older answer never overwrites a newer one. Concurrent loads of a folder share one listing. A caller's `AbortSignal` withdraws only that caller: an answer is dropped as abandoned only if every caller waiting on it aborted. The view aborts a folder's load when the folder is collapsed.

**Errors.** A failed first listing is the folder's typed state (`failed`, an `error` node, `loadError` in the projection); it is never turned into an empty folder. The view shows it with Retry. A failed refresh of a loaded folder keeps what was known and reports the error. The provider stays usable.

**Refresh.** `refresh()` re-lists every loaded folder at once. `refresh(ids)` re-lists those folders and every loaded folder inside them, which covers a workspace, a root or a directory. `refreshAround(paths)` re-lists the nearest loaded folders after one of Yavin's own operations. Each goes through the same reconciliation, so identities and UI state survive. Overlapping refreshes need no queue, because the newest listing of each folder wins.

**Multi-root.** `setRoots(paths)` keeps roots that stay, with everything known under them; forgets roots that go; adds new ones unloaded; and emits `reset`. Roots are separate nodes, never flattened into one hierarchy. With one root, the view shows it as the header above the tree; with several, each is a row of its own (see [Explorer view](#explorer-view)). The native side still opens one folder per window, so nothing in the product adds a second root yet; the view and store are ready for it.

**The store.** It keys state by node id and records the path each entry was recorded under. It follows the provider:

- `renamed` moves the state of the node and its subtree to the new ids, so a renamed folder stays expanded and a moved file stays selected.
- `deleted` drops the state.
- `reset` clears selection and focus.

Its API is by node id: `ids(set)`, `setExpanded`, `setSelection`, `anchor`/`focused` and their setters, `reveal(path)`. `paths(set)` gives the recorded paths for the session. Each set's `ids` is the same object until that set changes, so moving the selection never re-flattens the tree.

**Performance.** Measured in the provider tests, in folders of 1,000 files:

| Files   | Loading every folder | One change applied and projected |
| ------- | -------------------- | -------------------------------- |
| 10,000  | 90 ms                | about 10 ms                      |
| 100,000 | 0.7 s                | about 7 ms                       |
| 500,000 | 3 s                  | about 6 ms                       |

That is one listing and one path rebuilt, not a tree rebuild. In the UI, a folder of 20,000 files expands in about 0.7 s and renders about 34 rows, because virtualization is unchanged.

What is still proportional to the loaded tree:

- `refresh()`, `rescan` and `refresh(ids)` scan the loaded folders to find those in scope. This happens on explicit refreshes and lost-notification rescans, never per change.
- The view's row flattening walks the expanded part of the tree on each change, as before.

**Invariants**

1. The Explorer is a projection of resource and workspace state and is never the source of filesystem truth.
2. Filesystem changes enter the Explorer through the provider boundary, never by the view mutating a tree.
3. Explorer node identity is resource-based (`ResourceId`) and stable across refreshes.
4. An older listing never overwrites a newer one; an abandoned one changes nothing.
5. A failed listing is an error state, never an empty folder.
6. One change re-lists at most the folders it shows in; it never rebuilds the tree.
7. The Explorer store holds UI state only, and it follows renames and deletions.

### Explorer view

The Explorer view (`Sidebar`, `TreeRow`, `explorer/menu.tsx`, `explorer/actions.ts`) renders the provider's projection with the store's state. It keeps no filesystem facts and makes no filesystem decisions of its own.

```text
WorkspaceManager (native: one folder per window)
      ↓ list_workspace_files, resource-changes
ExplorerProvider      nodes · ids · view keys · per-folder state · capabilities · roots
      ↓ projections()             ↓ events
ExplorerStore         expansion · selection · anchor · focus · reveal   (one per workspace, in App)
      ↓
flattening            projection + expanded ids → visible rows, lookup tables, folders to list
      ↓
virtualized Sidebar   rows keyed by view key; state by node id; Git decorations by path
```

**Identity.** A row's state is keyed by the node id (the resource's `ResourceId`). Its React key is the provider's view key, which is given when the provider first learns of the node and kept through renames and moves. A renamed row is therefore the same element: its selection, its expansion and its keyboard focus survive. Rows carry `data-id`; the keyboard handler and focus management read it, never a path.

**Roots.**

- **One root:** the header above the tree is the root and its entries start at depth 0, as before.
- **Several roots:** each root is a top-level tree row (`aria-level` 1) with its entries below it. Each root expands and collapses on its own. Selection, Shift/Ctrl ranges, arrow keys, Home/End and type-to-find all run across roots.
- **Header buttons** (New File, New Folder) act on the root holding the focused row.
- **Drops across roots** are moves like any other.
- **New roots** are shown expanded the first time they appear.

**Capabilities.** `explorer/actions.ts` maps each action to the provider capability it needs: open, new file, new folder, rename, delete, cut and move, copy and duplicate, paste, refresh. It is the one place those checks live.

- **Context menus** hide what is not supported. For example, a root has no Rename, Delete or Cut.
- **Keyboard shortcuts** (F2, Delete, Ctrl+X/C/V/D/N), **header buttons** and **drag and drop** check the same mapping: a node that cannot be moved cannot be dragged, and a folder that cannot take entries is no drop target.
- **Create and paste** check the folder they would put things in.

**Loading and errors.** Under an expanded folder, the view shows the provider's state:

- **Loading…** while its listing is on its way.
- **⚠ and the error, with Retry**, if it failed. A folder whose first listing failed shows no children. A loaded folder whose refresh failed shows the error above what is still known of it.
- Retry is `provider.retry(id)`: the folder is listed if it was never listed, and re-listed otherwise.
- The view starts listings for expanded, unloaded folders and aborts them when the folder is collapsed; the provider's per-caller cancellation and generations decide what is applied. There is no second loading mechanism.

**Reveal.** `explorerStore.reveal(path)`:

1. finds the path's root and the folders above it (`provider.ancestorsOf`, from the path alone)
2. expands them
3. has the provider list them, outermost first
4. selects the target and makes it the focused row, which the view scrolls into view without taking keyboard focus

A newer reveal supersedes one still listing. Revealing the active editor, a search result opened, a Git change opened, a Quick Open pick and View › Reveal Active File in Explorer all go through this one implementation. The view does no traversal.

**Selection and expansion.** Both are store state.

- **Rename or move:** state follows the node's new identity.
- **Refresh:** nothing collapses, because reconciliation keeps identities.
- **Deletion:** the deleted entries leave the selection, and nothing else is selected in their place, as before.
- **Collapse All:** collapses every folder; with one root the root itself stays open, with several every root collapses.

**Mutations.** Every create, rename, move, copy, paste, duplicate and delete goes from the view to App's handlers, then through the native command, which is a Module 03 operation with its Module 04 intent. The tree is updated by the provider:

- `refreshAround` re-lists the affected folders as each of Yavin's own operations finishes.
- A successful rename or delete is announced to the provider (`moved`, `removed`), so identities and UI state follow at once.
- The watcher's report of the same change is then reconciled like any other.

The view never inserts a result into a tree itself. A collision (a copy or a move onto an existing name) is refused by the native side and reported.

**No folder.** With no folder open, the Explorer shows a collapsible **No Folder Opened** section ("You have not yet opened a folder." and an Open Folder button), outside the tree, which only ever holds the tree's rows. The recent folders are on the Welcome page.

**Git decorations** stay the Git store's. Rows look them up by the resource's path when they render; the provider and store know nothing of Git.

**Session.** `session.json` keeps, per folder: the expanded folders, the selection (up to 100 entries) and the focused entry, all as paths, plus the scroll offset. The two new fields are optional, so older files still load. The store for a workspace is made when the window has taken the folder, which is also when the provider knows its root, so the saved paths resolve to nodes. The tree is only handed to the view once the workspace path is set, which avoids the Module 07 startup race.

**Accessibility.**

- Rows are `treeitem`s with `aria-level`, `aria-selected`, and `aria-expanded` on folders and roots.
- There is exactly one tab stop (roving tabindex), and the tree is `aria-multiselectable`.
- Error rows are `alert`s.
- After a rename, keyboard focus returns to the renamed row, which is the same element.

**Performance.**

- Flattening runs when the projection, the expanded set or an inline edit changes, never for selection or focus.
- Rows are memoized on their node object, so a change in one folder re-renders the rows whose nodes changed. In the UI test, adding one file to a folder of 20,000 re-renders fewer than 60 rows.
- A folder of 100,000 files expands in about 2.3 s (mostly the listing itself) and renders fewer than 200 rows. An arrow key in it takes about 90 ms, which was 255 ms before the set-identity fix.
- Cut and dragged states are sets, looked up in O(1) per row.
- Only the rows in view are drawn, from the tree's measured height. The tree stays mounted, hidden, while another view (Search, Source Control, ...) is showing: remounting it left the measurement watching a detached element, so a tree came back with only a handful of rows drawn and its scroll position lost. A measurement taken while hidden is ignored.

**Invariants**

1. Explorer UI state never becomes the source of filesystem truth.
2. Filesystem mutations go through the existing operation pipeline; the view never edits the tree.
3. Explorer identity is based on stable resource and node identity, not display paths: state by node id, React identity by view key.
4. Every Explorer action is checked against provider capabilities, whichever way it is invoked.
5. A folder's loading and failure are shown as such, never as an empty folder.

## Rules and references

Follow `../GEMINI.md`: small changes, explicit errors, safe Rust, minimal permissive dependencies, and relevant tests. The user's TypeScript requirement supersedes the previous JavaScript wording.

Native replacement uses [Rust filesystem rename semantics](https://doc.rust-lang.org/std/fs/fn.rename.html). Window exposure follows [Tauri capabilities](https://v2.tauri.app/security/capabilities/); custom filesystem commands also validate their inputs in Rust.
