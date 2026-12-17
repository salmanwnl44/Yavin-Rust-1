import { expect, test } from "@playwright/test";
import type { Page } from "@playwright/test";

/**
 * How long the app may take to become interactive, over and above a test's own budget.
 *
 * There is one budget now. The suite runs against the built bundle (#709), which loads in three
 * requests with no module graph to compile on demand, so what this covers is the app mounting and
 * nothing else -- the distinction two budgets existed to draw (#639) has no second case left.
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
 * The slack `openApp` adds to the calling test's own timeout.
 *
 * Separate from `STARTUP`, and larger, on purpose. This is only slack on the test's clock -- it
 * costs nothing unless a test actually runs that long -- whereas `STARTUP` is the budget that
 * decides how quickly a real mount failure is reported. Collapsing them would make the second
 * number serve the first's job again, which is the mistake #639 was.
 */
export const EXTRA_TIME = 60_000;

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
  // What the page itself said while it was failing to mount (#684).
  //
  // The app intermittently fails to mount -- about one page load in 550, on a warm server, with
  // the navigation answered in 54 ms -- and takes an unrelated pull request down with it. Three
  // in a row so far. Every occurrence said only that the landmark never appeared, which is the
  // one thing already obvious from the test failing.
  //
  // A throw in a startup effect renders nothing at all, because the root has no error boundary
  // (ED-7), so a blank page is exactly what the most likely cause looks like. The browser knows
  // why and nobody was asking it. Collected before the navigation, so nothing is missed.
  const said: string[] = [];
  page.on("pageerror", (error) => said.push(`page error: ${error.message}`));
  page.on("console", (message) => {
    if (message.type() === "error") said.push(`console error: ${message.text()}`);
  });

  // Every open gets the same budget: there is no cold case left to tell apart (#720). The slack
  // added to the test's own clock stays separate from it, and larger -- see `EXTRA_TIME`.
  test.setTimeout(test.info().timeout + EXTRA_TIME);
  const navigated = Date.now();
  await page.goto("/");
  const ms = Date.now() - navigated;

  // The message is built before the wait, so what the page says during the wait cannot be in it.
  // Hence catch-and-append rather than a better message: the original is kept whole and the
  // page's own account is added under it.
  try {
    await expect(
      page.getByRole("complementary", { name: "Activity Bar" }),
      explain({ ms }),
    ).toBeVisible({ timeout: STARTUP });
  } catch (failure) {
    const because = failure instanceof Error ? failure.message : String(failure);
    throw new Error(`${because}\n\n${whatThePageSaid(said)}`);
  }
}

/**
 * The page's own account of why it did not mount, for the end of a failure message.
 *
 * Exported so it can be tested without an app that fails to start, which is the whole difficulty
 * with #684: it happens about once in 550 page loads and never on demand.
 *
 * Silence is reported as silence, and deliberately so. "The page reported no errors" rules out
 * a throw in a startup effect, which is the first thing anyone will want to know and is real
 * evidence -- whereas an empty section reads as a section nobody filled in.
 */
export function whatThePageSaid(
  said: readonly string[],
  doing = "while it was failing to mount (#684)",
): string {
  if (said.length === 0) {
    return (
      `The page reported no errors of its own ${doing}, so nothing threw and no module failed ` +
      "to load. Whatever went wrong did so quietly."
    );
  }
  // Repeats collapse: a render loop can say the same thing hundreds of times and bury the first
  // error, which is the one that matters.
  const counted = new Map<string, number>();
  for (const line of said) counted.set(line, (counted.get(line) ?? 0) + 1);
  const lines = [...counted].map(([line, times]) => (times > 1 ? `${line} (×${times})` : line));
  return `The page said this ${doing}:\n  ${lines.join("\n  ")}`;
}

/**
 * The failure message: how long the app was given, and how much of it the navigation took.
 *
 * Exported so `startup.spec.ts` can assert that it says both.
 *
 * `the app did not become interactive` on its own said nothing about which half was slow, and the
 * three pull requests in #639 each spent a review cycle on that: the test named in the failure
 * had nothing to do with the change, and nothing in the output said so.
 *
 * It used to report whether the development server had been warmed, which was the other half of
 * the answer while the suite ran against `vite dev`. It does not run against one now (#709), so
 * there is no server to be cold and nothing to compile on request: a slow navigation against a
 * static bundle means the machine, and a fast navigation with no landmark still means the app.
 */
export function explain(at: { ms: number }): string {
  return (
    `the app did not become interactive within ${STARTUP} ms. The navigation itself took ` +
    `${at.ms} ms, against a built bundle served as three requests. If the navigation was fast ` +
    `and the landmark never appeared, the app did not mount and this is a product failure; if ` +
    `the navigation itself was slow, the machine serving or fetching it was.`
  );
}
