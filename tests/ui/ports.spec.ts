import { test, expect } from "@playwright/test";
import type { Page } from "@playwright/test";
import { openApp } from "./app-harness";

/**
 * The Ports view's kill guard, as the renderer sees it (WS-9.2).
 *
 * Every row arrives already classified -- Yavin itself, what started Yavin, a process one of
 * Yavin's features is running, something started under one, or a free-standing service -- and
 * what the view offers follows from that: the feature's own stop command for Yavin's own
 * processes, nothing at all for Yavin and its parents, and for everything else a single-process
 * Stop with the tree kill behind a second, labelled action.
 */

interface Call {
  command: string;
  args: Record<string, unknown>;
}

/**
 * A desktop with nothing but the Ports view wired up: the native side answers the handful of
 * commands the window asks for on open, and records every call so a test can say which stop
 * command a button sent.
 */
async function desktop(page: Page, ports: unknown[]) {
  await page.addInitScript((listed) => {
    const calls: Call[] = [];
    const callbacks: Record<number, (event: unknown) => void> = {};
    let nextId = 1;
    Object.assign(window, {
      __calls: calls,
      isTauri: true,
      __TAURI_INTERNALS__: {
        metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
        transformCallback: (callback: (event: unknown) => void) => {
          const id = nextId++;
          callbacks[id] = callback;
          return id;
        },
        unregisterCallback: (id: number) => delete callbacks[id],
        invoke: async (command: string, args: Record<string, unknown> = {}) => {
          if (command === "plugin:event|listen") return nextId++;
          calls.push({ command, args });
          if (command === "get_default_workspace") return "/work";
          if (command === "list_workspace_files")
            return { path: "/work", name: "work", is_dir: true, children: [] };
          if (command === "list_listening_ports") return listed;
          return null;
        },
      },
      __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
    });
  }, ports);
  await openApp(page);
  await expect(page.getByRole("menubar")).toBeVisible();
}

/** Opens the bottom panel, selects Ports and switches to the machine-wide scope. */
async function showPorts(page: Page) {
  await page.getByRole("menubar").getByRole("menuitem", { name: "Terminal", exact: true }).click();
  await page
    .getByRole("menu", { name: "Terminal", exact: true })
    .getByRole("menuitemcheckbox", { name: "Show / Hide Panel", exact: true })
    .click();
  await page
    .getByRole("tablist", { name: "Panel views" })
    .getByRole("tab", { name: "PORTS" })
    .click();
  await page.getByRole("tab", { name: "Global" }).click();
  return page.getByRole("region", { name: "Ports" });
}

const calls = (page: Page, command: string) =>
  page.evaluate(
    (name) => (window as unknown as { __calls: Call[] }).__calls.filter((c) => c.command === name),
    command,
  );

/** One row per kind the guard can report, so one fixture covers the whole table. */
const EVERY_KIND = [
  { port: 135, address: "0.0.0.0", pid: 4, process: "System", owner: "system", feature: null },
  {
    port: 5000,
    address: "127.0.0.1",
    pid: 1000,
    process: "yavin.exe",
    owner: "yavin",
    feature: null,
  },
  {
    port: 5001,
    address: "127.0.0.1",
    pid: 900,
    process: "pwsh.exe",
    owner: "startedYavin",
    feature: null,
  },
  {
    port: 5858,
    address: "127.0.0.1",
    pid: 1200,
    process: "node.exe",
    owner: "yavinFeature",
    feature: "debugSession",
  },
  {
    port: 5173,
    address: "127.0.0.1",
    pid: 1101,
    process: "node.exe",
    owner: "startedByYavin",
    feature: "terminal",
  },
  {
    port: 8080,
    address: "0.0.0.0",
    pid: 2000,
    process: "nginx.exe",
    owner: "freeStanding",
    feature: null,
  },
];

test("a port one of Yavin's features is running offers that feature's action, not a kill", async ({
  page,
}) => {
  await desktop(page, EVERY_KIND);
  const ports = await showPorts(page);

  // The debug adapter on 5858 is the debug session's own process: stopping it through the
  // session is what keeps Yavin's record of that session right.
  await expect(
    ports.getByRole("button", { name: "Stop Debugging for the process on port 5858" }),
  ).toBeVisible();
  await expect(
    ports.getByRole("button", { name: "Stop the process on port 5858", exact: true }),
  ).toHaveCount(0);
  await expect(
    ports.getByRole("button", {
      name: "Stop port 5858 and everything it started",
    }),
  ).toHaveCount(0);
  // And the row says whose it is rather than only "Detected".
  await expect(ports.getByRole("row", { name: /5858/ })).toContainText("debug session");
});

test("Yavin itself, what started it and the system offer nothing to stop", async ({ page }) => {
  await desktop(page, EVERY_KIND);
  const ports = await showPorts(page);

  for (const port of [135, 5000, 5001]) {
    await expect(
      ports.getByRole("button", { name: `Stop the process on port ${port}`, exact: true }),
    ).toHaveCount(0);
    await expect(
      ports.getByRole("button", {
        name: `Stop port ${port} and everything it started`,
      }),
    ).toHaveCount(0);
  }
  await expect(ports.getByRole("row", { name: /5000/ })).toContainText("Yavin itself");
  await expect(ports.getByRole("row", { name: /5001/ })).toContainText("Started Yavin");
  await expect(ports.getByRole("row", { name: /135/ })).toContainText("The operating system");
});

test("Stop ends one process and the tree kill is a second, labelled action", async ({ page }) => {
  await desktop(page, EVERY_KIND);
  const ports = await showPorts(page);
  page.on("dialog", (dialog) => void dialog.accept());

  // A free-standing service: both actions are offered, and they are not the same command.
  await ports.getByRole("button", { name: "Stop the process on port 8080", exact: true }).click();
  await expect
    .poll(async () => (await calls(page, "stop_listening_process")).map((c) => c.args.pid))
    .toEqual([2000]);
  expect(await calls(page, "stop_listening_process_tree")).toEqual([]);

  await ports.getByRole("button", { name: "Stop port 8080 and everything it started" }).click();
  await expect
    .poll(async () => (await calls(page, "stop_listening_process_tree")).map((c) => c.args.pid))
    .toEqual([2000]);
});

test("the single-process stop says that what it started keeps running", async ({ page }) => {
  await desktop(page, EVERY_KIND);
  const ports = await showPorts(page);

  const asked: string[] = [];
  page.on("dialog", (dialog) => {
    asked.push(dialog.message());
    void dialog.dismiss();
  });
  // A dev server started in one of Yavin's terminals: Yavin's, but not a feature's own
  // process, so it is stopped from here -- one process at a time by default.
  await ports.getByRole("button", { name: "Stop the process on port 5173", exact: true }).click();
  await ports.getByRole("button", { name: "Stop port 5173 and everything it started" }).click();

  expect(asked[0]).toContain("Anything it started keeps running");
  expect(asked[1]).toContain("every process it started");
  // Both dismissed, so nothing was sent.
  expect(await calls(page, "stop_listening_process")).toEqual([]);
  expect(await calls(page, "stop_listening_process_tree")).toEqual([]);
  await expect(ports.getByRole("row", { name: /5173/ })).toContainText("Started in Yavin");
});
