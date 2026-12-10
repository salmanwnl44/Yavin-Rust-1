/**
 * The TestController (WS5): owns the test lifecycle and state for one workspace. It selects the
 * workspace's adapter, runs a selector (all / a file / a case / the previously-failed) through an
 * **injected authorized runner** (the checker-style allow-listed process service — never an
 * arbitrary command), and keeps the latest report. Runs are generation-guarded so a stale or
 * superseded run never overwrites a newer one, and `reset()` (a workspace switch) abandons any
 * in-flight run.
 */
import { selectAdapter } from "./adapters.ts";
import type { TestAdapter, TestCommand, TestSelector } from "./adapters.ts";
import type { TestReport } from "./model.ts";

/** Runs a command as argv, captures stdout, returns it with the exit code, and — for a runner
 * whose output format the native side had to choose (Cargo's, from the installed toolchain) —
 * the strategy it chose, so the adapter parses what was actually produced rather than guessing.
 * The host injects the authorized, allow-listed runner; the controller never spawns anything
 * itself. */
export type TestRunner = (
  command: TestCommand,
  signal: AbortSignal,
) => Promise<{ output: string; code: number; strategy?: string }>;

export type TestPhase = "idle" | "running" | "done" | "failed" | "cancelled";

export interface TestState {
  /** The detected adapter's id, or null if none fits this workspace. */
  readonly adapter: string | null;
  readonly phase: TestPhase;
  readonly report: TestReport | null;
  readonly error: string | null;
  /** Bumped by every run/reset; a completing run applies its result only if it is still current. */
  readonly generation: number;
}

/**
 * Whether the runner refused the run rather than running it: a non-zero exit with nothing in it
 * that could be parsed as a test, a compiler diagnostic or anything else (LANG-9).
 *
 * The rule lives here and not in a parser. The exit code only exists at this layer, and a parser
 * that called absence a failure would misreport a project that genuinely has no tests yet --
 * which exits zero, and stays a successful run of nothing.
 */
function refused(code: number, report: TestReport): boolean {
  return (
    code !== 0 &&
    report.summary.total === 0 &&
    report.compiled !== false &&
    (report.diagnostics ?? []).length === 0
  );
}

/** How many characters of the runner's own words are kept in the error. */
const KEPT_OUTPUT = 2000;

/** What to tell the user when the runner refused: its own words, because nothing else knows. */
function explain(output: string, code: number, adapter: string): string {
  const said = output.trim();
  const opening = `The ${adapter} test runner exited with code ${code} without running any tests.`;
  if (!said) return `${opening} It said nothing about why.`;
  // The tail, not the head: a runner that refuses says why last, after whatever it had already
  // printed.
  const kept = said.length > KEPT_OUTPUT ? `…${said.slice(-KEPT_OUTPUT)}` : said;
  return `${opening}\n\n${kept}`;
}

export function createTestController(options: {
  markerNames: readonly string[];
  run: TestRunner;
  adapters?: readonly TestAdapter[];
  now?: () => number;
}) {
  const adapter = selectAdapter(options.markerNames, options.adapters);
  const now = options.now ?? (() => performance.now());
  let state: TestState = {
    adapter: adapter?.id ?? null,
    phase: "idle",
    report: null,
    error: null,
    generation: 0,
  };
  const listeners = new Set<() => void>();
  let inFlight: AbortController | null = null;

  const emit = (next: Partial<TestState>) => {
    state = { ...state, ...next };
    for (const listener of [...listeners]) listener();
  };

  async function runSelector(selector: TestSelector): Promise<void> {
    if (!adapter) {
      emit({ phase: "failed", error: "No test framework detected in this workspace." });
      return;
    }
    inFlight?.abort(); // supersede any run in progress
    const myGen = state.generation + 1;
    const controller = new AbortController();
    inFlight = controller;
    emit({ phase: "running", error: null, generation: myGen });
    const started = now();
    try {
      const { output, code, strategy } = await options.run(
        adapter.command(selector),
        controller.signal,
      );
      if (myGen !== state.generation) return; // a newer run/reset superseded this one
      // `strategy` is only ever carried, never interpreted here: it says which of a runner's
      // output formats the native side asked for, and only the adapter knows what to do with it.
      const report = adapter.parse(output, now() - started, strategy);
      // The runner never started the tests: it exited unhappily and said nothing a report could
      // be made of. That is a failed run, and the output is the only explanation there is -- a
      // toolchain that refused the arguments, a runner that is not installed, a configuration it
      // would not accept (LANG-9). Reported as "done, 0 tests" before this, which is exactly
      // what a passing run of a project with no tests looks like.
      if (refused(code, report)) {
        emit({
          phase: "failed",
          report,
          error: explain(output, code, adapter.id),
        });
        return;
      }
      // A compile failure (Cargo) means no tests ran — a failed run, distinct from test failures,
      // and not a "done" state even though `summary.failed` is 0.
      const failed = report.summary.failed > 0 || report.compiled === false;
      emit({ phase: failed ? "failed" : "done", report, error: null });
    } catch (reason) {
      if (controller.signal.aborted) {
        if (myGen === state.generation) emit({ phase: "cancelled" });
        return;
      }
      if (myGen !== state.generation) return;
      emit({ phase: "failed", error: String(reason) });
    }
  }

  return {
    getState: (): TestState => state,
    subscribe(listener: () => void): () => void {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    adapter: (): TestAdapter | null => adapter,
    runAll: () => runSelector({ kind: "all" }),
    runFile: (file: string) => runSelector({ kind: "file", file }),
    runCase: (file: string, fullName: string) => runSelector({ kind: "case", file, fullName }),

    /** Re-runs the previously-failed tests: one case, or one file, or all when failures span files. */
    rerunFailed(): Promise<void> {
      const failed = (state.report?.files ?? []).flatMap((f) =>
        f.cases
          .filter((c) => c.status === "failed")
          .map((c) => ({ file: f.file, name: c.ancestors.concat(c.label).join(" "), full: c })),
      );
      if (failed.length === 0) return Promise.resolve();
      const files = new Set(failed.map((f) => f.file));
      if (failed.length === 1)
        return runSelector({
          kind: "case",
          file: failed[0]!.file,
          fullName: failedFullName(failed[0]!.full),
        });
      if (files.size === 1) return runSelector({ kind: "file", file: [...files][0]! });
      return runSelector({ kind: "all" });
    },

    /** Cancels an in-flight run; its state becomes `cancelled`. */
    cancel(): void {
      inFlight?.abort();
    },

    /** Abandons any run and clears results — for a workspace switch. */
    reset(): void {
      inFlight?.abort();
      emit({ phase: "idle", report: null, error: null, generation: state.generation + 1 });
    },
  };
}

function failedFullName(c: { ancestors: readonly string[]; label: string }): string {
  return c.ancestors.concat(c.label).join(" ");
}

export type TestController = ReturnType<typeof createTestController>;
