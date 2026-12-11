# Yavin IDE

A **local-first desktop IDE** built with React 19, TypeScript, Vite, Tailwind CSS 4, and Tauri 2. TypeScript owns the application logic and state; Rust provides native OS mechanics, scoped filesystem access, process isolation, and security enforcement. Monaco powers the editor; xterm.js + a custom `portable-pty`/ConPTY runtime power the terminal.

> **Status:** active development. The core IDE (editor, terminal, language intelligence, Git, tasks, debugging, settings) and the extension system (marketplace, signed registry, sandboxed extension host) are implemented and tested. AI assistance is planned and not connected yet; the AI panel and the Local History view are unfinished and hidden unless turned on under Settings › Preview features. The C2 contained-server capability is **disabled** (not shipped).
>
> **Supported platform:** Windows 10/11 x64 only. The Unix code paths compile, but macOS and Linux builds are not supported yet: search is bound to a bundled `rg.exe`, and no extension code runs off Windows. See [`ARCHITECTURE.md`](ARCHITECTURE.md) and the `*_DESIGN.md` / audit docs for details.

---

## Highlights

- **Editor** — Monaco 0.57 with multi-cursor, folding, bracket matching, snippets, sticky scroll, minimap, find/replace, and a document model with conflict-safe saves (`DocumentService` + `EditorModelBridge`, keyed by a canonical `ResourceId`).
- **Terminal** — production-grade custom runtime: `portable-pty`/ConPTY backend, xterm.js front end, flow-controlled output streaming, shell detection (cmd/PowerShell/pwsh/Git-Bash/zsh/bash/fish), multiple sessions, split panes, OSC shell integration, and OS-level process containment (Job Object / `killpg`).
- **Language intelligence (LSP)** — real LSP client supporting **11 language servers** (TypeScript, Pyright/Pylsp, rust-analyzer, gopls, clangd, JSON/CSS/HTML/YAML/Bash): completion, hover, go-to-definition, references, rename, code actions, diagnostics, semantic tokens, inlay hints, code lens, formatting.
- **Diagnostics & Problems** — LSP diagnostics plus project checkers (tsc, eslint, cargo, ruff), aggregated in an owner-keyed Problems panel with editor decorations.
- **Source control** — full Git integration (status, hunk staging, commit/amend, branches, tags, stash, history/graph, remotes, conflict resolution) **plus** a native **Local Git** store for local history, snapshots, and checkpoints.
- **Tasks & Run/Debug** — task runner with problem matchers; DAP-based debugging (currently Python/debugpy).
- **Workbench** — command palette, global/file/symbol search (ripgrep), explorer with multi-root support, settings (user + workspace scopes), status/activity bars, session & layout persistence.

See [`ARCHITECTURE.md`](ARCHITECTURE.md) for the full design and milestone history (EXT-, TERMINAL-, LG-, IDE- series).

---

## Getting started

**Prerequisites:** Node.js 24 LTS + npm, Rust (stable), the platform's [Tauri 2 prerequisites](https://v2.tauri.app/start/prerequisites/), and Git. On Windows: MSVC C++ build tools and the WebView2 runtime.

```sh
npm ci                 # install dependencies
pwsh scripts/setup-search.ps1   # once per checkout: fetches the bundled ripgrep (checksum-pinned);
                                # the desktop build and `cargo check` fail without it, naming it
node scripts/build-extension-host.mjs   # once per checkout: builds the extension host binary;
                                        # extensions do not run without it (the build succeeds)
npm run dev            # browser UI preview (no native filesystem)
npm run tauri dev      # full desktop app with native filesystem access
npm run build          # strict TypeScript check + production frontend bundle
npm run tauri build    # desktop installer (code signing is not configured)
```

**Common shortcuts:** `Ctrl+Shift+O` open workspace · `Ctrl+O` open file · `Ctrl+P` quick-open files · `Ctrl+Shift+P` command palette · `Ctrl+S` save.

---

## Project layout

```
.
├── src/                 # React/TypeScript frontend (editor, services, components)
│   ├── editor/          # Monaco integration, theming, language wiring
│   ├── components/      # UI (layout, panels, explorer, git, terminal, settings)
│   └── services/        # app logic: documents, resource, lsp, git, localgit,
│                        #   terminal, tasks, debug, settings, search, extensions, ai
├── src-tauri/           # Rust/Tauri backend
│   ├── src/             # commands: fs, git, lsp, dap, terminal, checkers, extensions…
│   └── crates/          # ide-workspace, ide-localgit, ide-terminal-protocol, ide-plugin-host
├── scripts/             # build, registry, mutation-test, and e2e tooling
├── tests/               # Playwright: tests/ui (mocked) and tests/real (packaged host)
├── registry/            # signed extension-registry metadata
└── benchmark/           # OpenVSX compatibility benchmark data
```

---

## Testing

```sh
npm test                       # frontend unit tests (Node built-in test runner)
npm run test:ui                # Playwright UI tests (mocked dev server)
npm run test:real-host         # Playwright against the packaged app (Windows)
cargo test --manifest-path src-tauri/Cargo.toml          # Rust tests
node scripts/security-mutations.mjs                       # security mutation suite
node scripts/conformance-mutations.mjs                    # VS Code conformance mutations
npm run typecheck              # tsc --noEmit
npm run format:check           # Prettier
```

A test's temporary folder is removed when the test ends, however it ends: the folder belongs to
a guard, so a failure or a panic does not leave it behind. To keep a run's folders for
inspection instead, set `YAVIN_KEEP_TEST_DIRS` to anything but `0` or the empty string — each
kept path is printed as it is left in place.

---

## Architecture principles

- **TypeScript owns logic & state; Rust owns OS mechanics & isolation.**
- **`ResourceId`** is the canonical resource identity; **`DocumentService`** is the single source of truth for document contents; **`EditorModelBridge`** is the Monaco↔document sync boundary.
- Subprocesses (LSP, DAP, terminal) share one **process-containment** mechanism (Windows Job Object / Unix process groups).
- Code execution (LSP, tasks, debugging, terminal) is gated behind **Workspace Trust**; extension code runs in a separate sandboxed host; the C2 contained-server capability is **disabled** by default.

Every menu and its commands: [`docs/menus.md`](docs/menus.md), generated from the command registry so it cannot drift.

Deeper references live in [`ARCHITECTURE.md`](ARCHITECTURE.md), [`PROCESS_CAPABILITY_DESIGN.md`](PROCESS_CAPABILITY_DESIGN.md), [`MENUS.md`](MENUS.md) (the original menu plan, kept as history), and the `C2_*` / audit documents.

---

## License

MIT — see [`LICENSE`](LICENSE). Bundled third-party tooling (e.g. ripgrep under `src-tauri/resources/search/`) retains its own license files.
