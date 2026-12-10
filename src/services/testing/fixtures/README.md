# Real `cargo test` output on a stable toolchain (LANG-9.2)

These are the bytes a real `cargo test` printed, as the native runner hands them to
`cargoText.ts`. They exist because libtest's JSON formatter is nightly-only: on the stable
toolchain this repository pins, and that almost every user has, Cargo's results arrive as
libtest's ordinary human output, and a parser for it is only trustworthy against output nobody
wrote by hand.

## How they were captured

A throwaway two-crate workspace (`alpha`, `beta`), no dependencies, built with
**cargo 1.100.0** / **rustc 1.100.0** on Windows 11:

- `alpha` — a lib whose `mod math::tests` holds `adds` and `divides`, where `divides` prints a
  line and then fails an `assert_eq!` with a message; a `mod tests` holding `slow`, ignored, and
  `networked`, ignored with the reason "needs a network"; an integration test in `tests/cli.rs`;
  and doc-tests on `add` and `sub`, of which `sub`'s fails.
- `beta` — a lib with one passing test in `mod suite`.

Each file is the run's **standard output followed by its standard error**, which is exactly
what `test_runner.rs` returns for this strategy: libtest writes its results to standard output
while Cargo writes its own `Running` / `Doc-tests` / `Compiling` headers and its compiler
errors to standard error, and the parser needs both.

| File                    | Command (`cargo test --no-fail-fast …`)    | What it shows                                                        |
| ----------------------- | ------------------------------------------ | -------------------------------------------------------------------- |
| `cargo-pass.txt`        | `-p beta`                                  | one passing unit test and an empty doc-test target                   |
| `cargo-failing.txt`     | `-p alpha math::tests`                     | a failure with captured stdout, a panic location, and `filtered out` |
| `cargo-ignored.txt`     | `-p alpha tests::`                         | `ignored` and `ignored, needs a network` beside a pass and a failure |
| `cargo-doctests.txt`    | `-p alpha --doc`                           | doc-tests, one passing and one failing                               |
| `cargo-build-error.txt` | `-p beta`, with `beta` made not to compile | two `error[E…]` blocks and `could not compile`; no tests ran         |
| `cargo-multi-crate.txt` | `--workspace`                              | five targets: two libs, an integration test and two doc-test targets |

Two things were changed, and nothing else: CRLF line endings became LF (`.gitattributes` stores
every text file with LF), and the capture machine's own folder in Cargo's `Compiling …` line
became `C:\src\cap`, because no local path belongs in the repository.

## What the bytes show

1. **Cargo's target headers are on standard error, the test results on standard output.** So a
   header never sits directly above the suite it announces in these files. Cargo runs test
   binaries one at a time and both streams keep their order, so the _k_-th
   `Running …` / `Doc-tests …` header is the _k_-th `running N tests` suite — which is how
   `cargoText.ts` pairs them.
2. **A target that runs no tests still prints a suite** — `running 0 tests` and a passing
   `test result:` line — for every doc-test target of a crate that has no doc-tests.
3. **`--report-time` is nightly-only, so there are no per-test durations.** Only the suite's own
   `finished in 0.00s`.
4. **A failure's captured output is a `---- <name> stdout ----` block** below a `failures:`
   line, holding whatever the test printed and then the panic, and the blocks are followed by a
   second `failures:` line listing the names.
5. **Paths are printed with backslashes** (`alpha\src\lib.rs:30:13`), and a doc-test's name is
   its own location: `alpha\src\lib.rs - sub (line 12)`.
6. **A build failure prints nothing at all on standard output**: the `error[E0308]` blocks,
   their ` --> file:line:col` lines and `error: could not compile …` are all on standard error.
7. **Cargo's own run-status errors look like compiler errors but are not**: `error: test failed,
to rerun pass …`, `error: doctest failed, …` and `error: 1 target failed:` all begin with
   `error: ` while the build succeeded.
