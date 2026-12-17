import { defineConfig } from "@playwright/test";

export default defineConfig({
  testDir: "./tests/ui",
  fullyParallel: false,
  workers: 1,
  // Never retried, here or on CI: a second attempt hides an intermittent product failure exactly
  // as well as it hides a flaky test, and this suite is the only gate on `tests/ui` (REL-8.2). A
  // test that cannot be made deterministic is named: said to be slow, or quarantined in a
  // describe that says what is open about it, with one retry of its own and nothing else's
  // (there is exactly one, in `tests/ui/terminal.spec.ts`). Never a policy.
  retries: 0,
  // Kept generous even though the built bundle loads in three requests: what this budget is
  // really for is a busy machine, not the module count.
  expect: { timeout: 10_000 },
  use: {
    baseURL: "http://127.0.0.1:1420",
    channel:
      process.env.PLAYWRIGHT_CHANNEL || (process.platform === "win32" ? "msedge" : undefined),
    trace: "retain-on-failure",
  },
  // The **built** application, not the development server (#709).
  //
  // A fresh browser context has a cold HTTP cache, so every test refetched the whole module
  // graph. Measured: 570 requests per `openApp` against `vite dev`, identical on every repeat,
  // against 3 against the built bundle. Over 555 tests that is 316,350 requests a job rather
  // than 1,665, and the Windows runner ran out of socket resources partway through -- the page
  // reported `net::ERR_NO_BUFFER_SPACE`, one of the failed requests being React's refresh
  // preamble, after which the app really could not mount. The error looked like a product
  // failure and was not.
  //
  // `VITE_TEST_HOOKS=1` keeps the hooks the suite reaches for (`__yavinPropose`,
  // `__yavinSetRoots`, `__yavinLsp`, `__yavinWorkspaces`, `__yavinFlushSession`), which were
  // gated on `import.meta.env.DEV` and so absent from any build. A build without the flag drops
  // all five -- verified, and `validate-artifact.mjs` now refuses an artifact that carries them.
  //
  // This also retires what #639 was about: there is no module graph left to compile on request,
  // so nothing can be slow because the server is still compiling.
  webServer: {
    command: "npm run build && npx vite preview --host 127.0.0.1 --port 1420 --strictPort",
    url: "http://127.0.0.1:1420",
    reuseExistingServer: false,
    // The build is part of starting the server now, and this is where the first-page cost went
    // (#720): it is paid once, here, before Playwright starts, rather than inside whichever test
    // happened to go first. `npm run build` was measured at 35 s on this machine, so 300 s is slack
    // for a loaded runner rather than a number anything is near.
    timeout: 300_000,
    env: { VITE_TEST_HOOKS: "1" },
  },
});
