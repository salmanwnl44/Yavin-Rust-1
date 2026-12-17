import { expect, test } from "@playwright/test";
import { readFileSync } from "node:fs";

import { COLD_STARTUP, explain, openApp, STARTUP, whatThePageSaid } from "./app-harness";
import { WARMUP_RECORD, type Warmup } from "./global-setup";

/**
 * #639: the `ui` suite fails on a cold development server rather than on the app.
 *
 * Three pull requests failed `the app did not become interactive`, each on a different and
 * unrelated test, each because the first `page.goto("/")` of the run paid for compiling a module
 * graph out of that test's own thirty seconds. `globalSetup` now pays for it where there is no
 * test to charge and no gate to fail.
 *
 * These tests are about the mechanism, not about the app: that the warm-up happened, that a warm
 * open is quick, and that a failure can say which of the two things went wrong.
 */

test("the development server was warmed before any test ran", () => {
  // Read defensively: with `globalSetup` not configured at all there is no file, and a raw
  // ENOENT stack is a worse answer than saying so. Measured -- the first version of this test
  // threw `ENOENT: ...yavin-ui-warmup.json` and left the reader to work out what that meant.
  let record: Warmup | undefined;
  try {
    record = JSON.parse(readFileSync(WARMUP_RECORD, "utf8")) as Warmup;
  } catch {
    record = undefined;
  }
  expect(
    record,
    `no warm-up record exists. Either playwright.config.ts has lost its ` +
      `globalSetup: "./tests/ui/global-setup.ts", or the setup did not run.`,
  ).toBeDefined();
  expect(
    record?.warm,
    `the global setup could not warm the server, so every budget in this run is the cold one: ` +
      `${record?.why ?? "no reason recorded"}`,
  ).toBe(true);
  // Not an upper bound on how long warming may take -- that is the whole point of doing it
  // outside a test -- but it must have actually done something. A warm-up that returned instantly
  // did not load the app.
  expect(record?.ms, "warming loaded the app rather than returning immediately").toBeGreaterThan(0);
});

test("with the server warm, opening the app is well inside the ordinary budget", async ({
  page,
}) => {
  const started = Date.now();
  await openApp(page);
  const ms = Date.now() - started;
  // The claim #639 makes is that the cold graph was the cost. If that is right, an open on a warm
  // server fits the ordinary budget with room to spare -- so this asserts half of it, which would
  // still fail loudly if warming stopped working and every open went back to paying the bill.
  expect(
    ms,
    `opening the app took ${ms} ms on a warm server, against a ${STARTUP} ms budget. If this is ` +
      `close to the budget, the warm-up is not doing its job and the next busy runner will fail ` +
      `the gate again.`,
  ).toBeLessThan(STARTUP / 2);
});

test("the two budgets are different, and the cold one is the larger", () => {
  // The bug was one number doing both jobs. If these ever converge again, a cold start and a
  // genuine mount failure are once more indistinguishable by budget.
  expect(COLD_STARTUP).toBeGreaterThan(STARTUP);
});

test("a failure says whether the server was cold or the app never mounted", () => {
  // A server that never answered: slow navigation, no warm-up.
  const cold = explain({
    record: { warm: false, ms: 4321, why: "Timeout 120000ms exceeded" },
    cold: true,
    budget: COLD_STARTUP,
    ms: 58_000,
  });
  expect(cold, "it says the server was not warmed").toContain("NOT warmed");
  expect(cold, "and quotes why, so the reader does not have to find the setup log").toContain(
    "Timeout 120000ms exceeded",
  );
  expect(cold, "and reports how long the navigation itself took").toContain("58000 ms");
  expect(cold, "and names the issue, so the reader knows it is known").toContain("#639");

  // An app that never mounted: fast navigation on a warm server. The same message has to lead to
  // the opposite conclusion, which is the distinction the old wording could not make.
  const broken = explain({
    record: { warm: true, ms: 9_000 },
    cold: false,
    budget: STARTUP,
    ms: 120,
  });
  expect(broken, "it says the server was warmed").toContain("warmed in 9000 ms");
  expect(broken, "and reports the fast navigation").toContain("120 ms");
  expect(broken, "and says that this one is the product's fault").toContain("product failure");
  expect(broken, "and does not claim the server was cold").not.toContain("NOT warmed");

  // The two have to read differently. A message that said the same thing both times is exactly
  // what `the app did not become interactive` was.
  expect(cold).not.toBe(broken);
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
