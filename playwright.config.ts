import { defineConfig } from "@playwright/test";

export default defineConfig({
  testDir: "./tests/ui",
  // Pays for the development server's first page load before any test can be charged for it
  // (#639). `webServer.url` waits for the server to answer, which is not the same as the server
  // having compiled the module graph Vite builds on request -- and the first `goto("/")` of a run
  // pays for all of it, inside whichever test went first.
  globalSetup: "./tests/ui/global-setup.ts",
  fullyParallel: false,
  workers: 1,
  // Never retried, here or on CI: a second attempt hides an intermittent product failure exactly
  // as well as it hides a flaky test, and this suite is the only gate on `tests/ui` (REL-8.2). A
  // test that cannot be made deterministic is named: said to be slow, or quarantined in a
  // describe that says what is open about it, with one retry of its own and nothing else's
  // (there is exactly one, in `tests/ui/terminal.spec.ts`). Never a policy.
  retries: 0,
  // The development server hands Monaco over as hundreds of separate modules, so the first
  // editor in a fresh browser can take several seconds to load on a busy machine.
  expect: { timeout: 10_000 },
  use: {
    baseURL: "http://127.0.0.1:1420",
    channel:
      process.env.PLAYWRIGHT_CHANNEL || (process.platform === "win32" ? "msedge" : undefined),
    trace: "retain-on-failure",
  },
  webServer: {
    command: "npm run dev -- --host 127.0.0.1",
    url: "http://127.0.0.1:1420",
    reuseExistingServer: false,
  },
});
