import { expect, test } from "@playwright/test";

import { explain, openApp, STARTUP, whatThePageSaid } from "./app-harness";

/**
 * How the `ui` suite reports a startup that did not happen.
 *
 * This was `cold-start.spec.ts`, and most of it was about `globalSetup` warming a development
 * server before any test could be charged for its first page load (#639). The suite runs against
 * the built bundle now (#709) -- three requests, nothing compiled on request -- so there is no
 * cold server to warm, no warm-up to have landed, and no second budget to tell apart from the
 * first. That machinery and its tests are gone (#720).
 *
 * What is left is what still has a subject: that an open against the built app is quick, and that
 * a page which does not mount says why.
 */

test("opening the app is well inside the budget", async ({ page }) => {
  const started = Date.now();
  await openApp(page);
  const ms = Date.now() - started;
  // Half the budget, not all of it. The point is headroom: if an open starts landing near
  // `STARTUP`, the next loaded runner fails the gate on a test that has nothing wrong with it,
  // which is the failure mode #639 and #709 were both really about.
  expect(
    ms,
    `opening the app took ${ms} ms against a ${STARTUP} ms budget. If this is close to the ` +
      `budget, the next busy runner will fail the gate again.`,
  ).toBeLessThan(STARTUP / 2);
});

test("a failure says how long the app was given and how much the navigation took", () => {
  // The two halves of the message have to lead to opposite conclusions, which is the distinction
  // `the app did not become interactive` could not make on its own.
  const slow = explain({ ms: 58_000 });
  expect(slow, "it reports how long the navigation itself took").toContain("58000 ms");
  expect(slow, "and names the budget").toContain(`${STARTUP} ms`);

  const broken = explain({ ms: 120 });
  expect(broken, "a fast navigation is reported as such").toContain("120 ms");
  expect(broken, "and that one is the product's fault").toContain("product failure");
  expect(slow, "while a slow one points at the machine").toContain("machine");
});

/**
 * #684: a page that does not mount says why.
 *
 * The app intermittently fails to mount -- about one page load in 550, on a warm server, with the
 * navigation answered in 54 ms -- and has taken three unrelated pull requests down. Every
 * occurrence reported only that the Activity Bar never appeared, which is the one thing the test
 * failing had already said.
 *
 * These test the reporting, not the app. The failure itself cannot be summoned: that is the whole
 * difficulty with #684.
 */

test("a page that threw during startup says what it threw", () => {
  const said = whatThePageSaid([
    "page error: Cannot read properties of undefined (reading 'workspace')",
    "console error: Failed to load module /src/main.tsx",
  ]);
  expect(said).toContain("Cannot read properties of undefined");
  expect(said).toContain("Failed to load module");
  expect(said).toContain("#684");
});

test("a page that said nothing is reported as having said nothing", () => {
  // Silence is evidence: it rules out a throw in a startup effect, which is the first thing
  // anyone debugging this will want to know. An empty section reads as one nobody filled in.
  const said = whatThePageSaid([]);
  expect(said).toContain("no errors of its own");
  expect(said).toContain("quietly");
  expect(said).toContain("#684");
});

test("the report says what the page was doing, so it can be reused", () => {
  // #685 reuses this for an editor that closed by itself, where "failing to mount" would be
  // wrong. The default stays the mount wording, because that is the common caller.
  expect(whatThePageSaid(["page error: boom"], "while the editor was closing")).toContain(
    "while the editor was closing",
  );
  expect(whatThePageSaid([], "while the editor was closing")).toContain(
    "while the editor was closing",
  );
  expect(whatThePageSaid(["page error: boom"])).toContain("failing to mount (#684)");
});

test("a repeated error is counted rather than repeated", () => {
  // A render loop can say the same thing hundreds of times and bury the first error, which is the
  // one that matters.
  const said = whatThePageSaid(
    Array.from({ length: 300 }, () => "page error: Maximum update depth"),
  );
  expect(said).toContain("(\u00d7300)");
  expect(said.split("Maximum update depth")).toHaveLength(2);
});

test("a real page that cannot load its modules reports the browser's own error", async ({
  page,
}) => {
  // The end-to-end half: a genuine blank page, made by refusing the entry module, and the failure
  // message carries what the browser said about it. Proves the listeners are attached before the
  // navigation and that the catch-and-append path runs -- neither of which the unit tests above
  // can show.
  // The entry module, under either name: the development server serves `/src/main.tsx` and a
  // build serves `/assets/index-<hash>.js`. The suite runs against the build (#709), and this
  // test is about a page with no entry module, not about how the entry is spelled.
  await page.route(/\/src\/main\.tsx$|\/assets\/index-[^/]*\.js$/, (route) => route.abort());

  const failure = await openApp(page).then(
    () => null,
    (error: Error) => error,
  );

  expect(
    failure,
    "a page with no entry module must not be reported as a started app",
  ).not.toBeNull();
  // The original message is kept whole ...
  expect(failure?.message).toContain("did not become interactive");
  // ... and the page's own account is under it.
  expect(failure?.message).toMatch(/console error:|page error:/);
  expect(failure?.message).toContain("#684");
});
