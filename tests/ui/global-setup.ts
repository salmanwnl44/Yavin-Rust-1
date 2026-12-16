import { chromium, type FullConfig } from "@playwright/test";
import { writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

/**
 * Where the warm-up records what it found, for `app-harness.ts` to quote in a failure message.
 *
 * A file rather than an environment variable because `globalSetup` and the workers are separate
 * processes: a variable set here is not visible there. Playwright has no other channel for a
 * value that every worker needs and no test produces.
 */
export const WARMUP_RECORD = join(tmpdir(), "yavin-ui-warmup.json");

export type Warmup = {
  /** Whether the first navigation reached an interactive app. */
  readonly warm: boolean;
  /** How long that first navigation took, in milliseconds. */
  readonly ms: number;
  /** What went wrong, if anything did. */
  readonly why?: string;
};

/** How long the warm-up itself may take. Generous: it is paying a cost, not asserting one. */
const WARMUP_BUDGET = 120_000;

/**
 * Pays for the development server's first page load before any test is allowed to depend on it
 * (REL-8, #639).
 *
 * `webServer.url` makes Playwright wait for the server to *answer*, which is not the same as the
 * server having transformed the module graph. Vite compiles on request, and the app hands Monaco
 * over as hundreds of separate modules, so the first `page.goto("/")` of a run pays for all of it
 * -- inside whichever test happened to go first, out of that test's budget. On a runner with
 * several workflows in flight that bill has come to more than thirty seconds, and the test that
 * drew the short straw failed with `the app did not become interactive`. Three pull requests
 * failed that way, each on a different and unrelated test.
 *
 * So the first navigation happens here, where there is no test to charge it to and no gate to
 * fail. What the tests then measure is a warm server, which is the thing they are actually about.
 *
 * This deliberately opens a real browser rather than fetching `/`. A fetch would transform the
 * entry module and stop there; the hundreds of modules that cost the time are the ones the entry
 * goes on to import, and only a browser that runs it asks for those.
 *
 * It does not fail the run when it cannot warm the server. Warming is an optimisation -- every
 * test still waits for the app on its own -- and a `globalSetup` that throws reports itself as
 * the failure, which would hide the product failure this suite exists to find. What it does
 * instead is write down what happened, so a test that fails later can say whether the server was
 * ever ready.
 */
export default async function globalSetup(config: FullConfig): Promise<void> {
  const use = config.projects[0]?.use ?? {};
  const baseURL = use.baseURL ?? "http://127.0.0.1:1420";
  const channel = use.channel ?? undefined;

  const started = Date.now();
  let record: Warmup;
  let browser;
  try {
    browser = await chromium.launch({ channel });
    const page = await browser.newPage();
    await page.goto(baseURL, { timeout: WARMUP_BUDGET, waitUntil: "load" });
    await page
      .getByRole("complementary", { name: "Activity Bar" })
      .waitFor({ state: "visible", timeout: WARMUP_BUDGET });
    record = { warm: true, ms: Date.now() - started };
    console.log(`[ui] development server warmed in ${record.ms} ms`);
  } catch (error) {
    record = {
      warm: false,
      ms: Date.now() - started,
      why: error instanceof Error ? error.message : String(error),
    };
    // A warning, not a failure: see the note above about what a throwing `globalSetup` hides.
    console.warn(
      `[ui] could not warm the development server after ${record.ms} ms; tests will pay for the ` +
        `first load themselves. ${record.why}`,
    );
  } finally {
    await browser?.close();
  }

  writeFileSync(WARMUP_RECORD, JSON.stringify(record), "utf8");
}
