import { expect, test } from "@playwright/test";
import type { Page } from "@playwright/test";
import { readFileSync } from "node:fs";

import { WARMUP_RECORD, type Warmup } from "./global-setup";

/**
 * How long the app may take to become interactive on a *warm* server, over and above a test's own
 * budget.
 *
 * This is the ordinary case and the number that matters: `globalSetup` has already paid for the
 * module graph, so what is left is the app mounting, not Vite compiling.
 *
 * It was ten seconds when the warm-up landed, on the reasoning that a page not mounted in ten
 * seconds is a page that is not mounting. CI disproved that within a day: a run with 550 tests
 * across parallel workers missed it on `terminal.spec.ts:1758` with the navigation itself at
 * 51 ms and the server warmed in 7,356 ms -- so the server was warm, the page was fetched at
 * once, and mounting a development-mode React app simply took longer than ten seconds on a
 * runner that was doing a great deal else at that moment. One failed, one flaky, 548 passed.
 *
 * So the budget is not a performance assertion, and ten seconds was being read as one. What it is
 * for is telling a mount failure apart from a slow compile, and twenty-five seconds does that job
 * as well as ten while leaving room for a loaded runner: a page that has not mounted in
 * twenty-five seconds on a warm server is not mounting, and a cold compile still has its own
 * budget on top. The cost is that a genuine mount failure takes fifteen seconds longer to say so,
 * which is worth paying for not failing PRs that have nothing wrong with them.
 */
export const STARTUP = 25_000;

/**
 * How long the *first* page of a run may take, when the warm-up could not pay for it.
 *
 * Two budgets rather than one, because `STARTUP` used to conflate two different things: the time
 * to compile a cold module graph, and the time for an app to mount once it is compiled. One
 * number for both means either a cold start loses the race on a busy runner, or every real mount
 * failure waits out the cold-start budget before it says so. Both happened (#639).
 */
export const COLD_STARTUP = 60_000;

/** Whether any test in this worker has already opened the app. */
let opened = false;

/** What `globalSetup` recorded, read once per worker. */
let warmup: Warmup | undefined;
function warmupRecord(): Warmup | undefined {
  if (warmup === undefined) {
    try {
      warmup = JSON.parse(readFileSync(WARMUP_RECORD, "utf8")) as Warmup;
    } catch {
      // No record: the suite was run without the global setup, which is a thing a developer does
      // when running one spec by hand. Not an error, and not something to report as one.
      warmup = { warm: false, ms: 0, why: "no warm-up record was written" };
    }
  }
  return warmup;
}

/**
 * Opens the app and waits for it to be interactive, before a test touches anything.
 *
 * Startup is not what any of these tests measures, and it is not theirs to pay for out of the
 * budget their own assertions need -- so it is *added* to the budget here rather than taken out
 * of it. A test that used to spend its whole thirty seconds waiting for the activity bar to
 * exist now has its own thirty seconds to assert in on top.
 *
 * And when the app really does not start, that is what the failure says. Before this helper, the
 * first thing a test did was click a button, so a run that had not finished starting failed with
 * `waiting for getByTitle('Source Control (Ctrl+Shift+G)')` -- which reads as a missing button.
 * The button was never missing (REL-5.11, #594).
 *
 * The activity bar is the signal because it is the app's own chrome: it is there once the app has
 * mounted, whether or not a folder is open, and it is the landmark every one of these tests goes
 * through to reach anything else.
 */
export async function openApp(page: Page): Promise<void> {
  // The first open in a worker gets the cold budget only when the warm-up did not land. If it
  // did, the module graph is already compiled and this page has no more excuse than any other.
  const record = warmupRecord();
  const cold = !opened && !record?.warm;
  const budget = cold ? COLD_STARTUP : STARTUP;
  opened = true;

  // The *added* budget is always the cold one, and deliberately does not depend on the branch
  // above. This number is only slack on the test's own clock -- it costs nothing unless a test
  // actually runs that long -- and making it conditional would mean a test could not say what its
  // own timeout is, which `app-start.spec.ts` asserts. What the branch decides is the
  // `toBeVisible` budget below, which is the number that governs how fast a real mount failure
  // is reported.
  test.setTimeout(test.info().timeout + COLD_STARTUP);
  const navigated = Date.now();
  await page.goto("/");
  const ms = Date.now() - navigated;

  await expect(
    page.getByRole("complementary", { name: "Activity Bar" }),
    explain({ record, cold, budget, ms }),
  ).toBeVisible({ timeout: budget });
}

/**
 * The failure message, which has to distinguish an app that did not mount from a server that was
 * still compiling.
 *
 * Exported so `cold-start.spec.ts` can assert that it does.
 *
 * `the app did not become interactive` was true of both and told you which neither time. The
 * three pull requests in #639 each spent a review cycle on that ambiguity: the test named in the
 * failure had nothing to do with the change, and nothing in the output said so.
 */
export function explain(at: {
  record: Warmup | undefined;
  cold: boolean;
  budget: number;
  ms: number;
}): string {
  const server = at.record?.warm
    ? `the development server was warmed in ${at.record.ms} ms before this run`
    : `the development server was NOT warmed (${at.record?.why ?? "no record"}), so this page may ` +
      `be paying for the module graph`;
  return (
    `the app did not become interactive within ${at.budget} ms ` +
    `(${at.cold ? "cold" : "warm"} budget). The navigation itself took ${at.ms} ms, and ` +
    `${server}. If the navigation was fast and the landmark never appeared, the app did not ` +
    `mount and this is a product failure; if the navigation itself was slow, the server was ` +
    `still compiling and this is #639.`
  );
}
