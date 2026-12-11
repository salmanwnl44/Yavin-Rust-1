import { expect, test } from "@playwright/test";
import type { Page } from "@playwright/test";

/**
 * How long the app may take to become interactive, over and above a test's own budget.
 *
 * The development server hands Monaco over as hundreds of separate modules, so the first page of
 * a run waits while they are compiled and every page after it does not.
 */
export const STARTUP = 30_000;

/**
 * Opens the app and waits for it to be interactive, before a test touches anything.
 *
 * Startup is not what any of these tests measures, and it is not theirs to pay for out of the
 * budget their own assertions need -- so it is *added* to the budget here rather than taken out
 * of it. A test that used to spend its whole thirty seconds waiting for the activity bar to
 * exist now has thirty seconds of waiting plus its own thirty to assert in.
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
  test.setTimeout(test.info().timeout + STARTUP);
  await page.goto("/");
  await expect(
    page.getByRole("complementary", { name: "Activity Bar" }),
    "the app did not become interactive",
  ).toBeVisible({ timeout: STARTUP });
}
