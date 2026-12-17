import { test, expect } from "@playwright/test";
import { EXTRA_TIME, openApp } from "./app-harness";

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
    // `EXTRA_TIME`, not `STARTUP`: the slack added to a test's clock is deliberately a separate
    // and larger number than the budget the landmark itself gets, so that collapsing the two
    // cannot quietly make one serve the other's job again (#639).
  ).toBe(own + EXTRA_TIME);
  // And the app is interactive by the time the helper returns: this click, the one that used to
  // do the waiting, has the whole of the test's own budget to itself.
  await page.getByTitle("Source Control (Ctrl+Shift+G)").click();
  await expect(page.getByRole("complementary", { name: "Source control" })).toBeVisible();
});
