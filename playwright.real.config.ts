import { defineConfig } from "@playwright/test";

/**
 * The packaged application with its real extension host (`tests/real`), run by
 * `scripts/e2e-real-host.mjs` -- no development server, no mocks.
 */
export default defineConfig({
  testDir: "./tests/real",
  fullyParallel: false,
  workers: 1,
  timeout: 180_000,
  expect: { timeout: 20_000 },
  use: { trace: "retain-on-failure" },
  // Two projects over the same files, so what each one covers is visible in the test list and in
  // the report (REL-8.1). `scripts/e2e-real-host.mjs` runs `packaged` unless told otherwise, so
  // the job on a tag never runs a test that needs a session it does not have.
  projects: [
    {
      name: "packaged",
      // Everything the application can be held to on any machine.
      grepInvert: /@os-foreground/,
    },
    {
      // What only a machine with a session can answer: a window given the foreground, taken from
      // it by another application, minimized and restored. Run by hand before a release
      // (RELEASE.md, 4d): `node scripts/e2e-real-host.mjs --skip-build --project os-foreground`.
      name: "os-foreground",
      grep: /@os-foreground/,
    },
  ],
});
