import { test, expect } from "@playwright/test";
import { COLD_STARTUP, openApp } from "./app-harness";

/**
 * REL-5.11 (#594): the app's startup is added to a test's budget, not taken out of it.
 *
 * Before, the first thing a test did was click a piece of the app's chrome, and the click's own
 * auto-wait stood in for a startup wait -- out of the same thirty seconds the test needed for
 * its assertions. A run under load that had not finished starting failed with
 * `waiting for getByTitle('Source Control (Ctrl+Shift+G)')`, which reads as a missing button and
 * sent the reader looking for one that was never missing. The `ui` job carries no retries by
 * design (#537), so each occurrence blocked whatever pull request was running, and the change
 * under review was never the cause.
 */
test("opening the app adds its startup to the test's own budget", async ({ page }) => {
  const own = test.info().timeout;
  await openApp(page);
  expect(
    test.info().timeout,
    "the startup allowance is added to the budget, not spent from it",
    // `COLD_STARTUP` rather than `STARTUP` since #639 split the two: the allowance added to a
    // test's clock is the larger of them unconditionally, so that this assertion can be made at
    // all. Which budget the landmark itself gets depends on whether the warm-up landed, and that
    // is not something a test can know in advance.
  ).toBe(own + COLD_STARTUP);
  // And the app is interactive by the time the helper returns: this click, the one that used to
  // do the waiting, has the whole of the test's own budget to itself.
  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  await expect(page.getByRole("complementary", { name: "Source control" })).toBeVisible();
});
