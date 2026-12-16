import { expect, test } from "@playwright/test";
import { readFileSync } from "node:fs";

import { COLD_STARTUP, explain, openApp, STARTUP } from "./app-harness";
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
