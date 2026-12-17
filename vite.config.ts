import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";
import { readFileSync } from "node:fs";

// The one version (EXT-24): the installer's, from tauri.conf.json; the window reads it as
// __YAVIN_VERSION__ (src/appVersion.ts).
const version = JSON.parse(
  readFileSync(new URL("./src-tauri/tauri.conf.json", import.meta.url), "utf8"),
).version;

const host = process.env.TAURI_DEV_HOST;

// https://vite.dev/config/
export default defineConfig(async () => ({
  plugins: [react(), tailwindcss()],
  define: { __YAVIN_VERSION__: JSON.stringify(version) },

  // Component names survive minification only in a test-hook build (#709).
  //
  // The UI suite runs against the built application, and one of its tests reads React's own
  // DevTools hook to check that typing re-renders neither `App` nor `CodeEditor`. It finds them
  // by `fiber.type.name`, which minification rewrites to a single letter -- so the test could
  // not find them at all and silently passed its search rather than its assertion.
  //
  // Tied to `VITE_TEST_HOOKS` rather than switched on for everyone: keeping names costs bytes in
  // the shipped bundle for a benefit only the suite gets, and `validate-artifact.mjs` already
  // refuses a release built with that flag.
  esbuild: { keepNames: process.env.VITE_TEST_HOOKS === "1" },

  // Vite options tailored for Tauri development and only applied in `tauri dev` or `tauri build`
  //
  // 1. prevent Vite from obscuring rust errors
  clearScreen: false,
  // 2. tauri expects a fixed port, fail if that port is not available
  server: {
    port: 1420,
    strictPort: true,
    host: host || false,
    hmr: host
      ? {
          protocol: "ws",
          host,
          port: 1421,
        }
      : undefined,
    watch: {
      // 3. tell Vite to ignore watching `src-tauri`
      ignored: ["**/src-tauri/**"],
    },
  },
}));
