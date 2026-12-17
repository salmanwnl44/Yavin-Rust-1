/**
 * What the Extensions view is told about the marketplace (FEXT-6): a cached index keeps the
 * verification that came with it, an update check that is no longer the current one publishes
 * nothing, updates are offered only from where a copy was installed, and two installs that each
 * need a permission review are reviewed one at a time instead of cancelling each other.
 */
import assert from "node:assert/strict";
import test from "node:test";
import { createSettingsRegistry } from "../../settings/settings.ts";
import { createExtensionRegistry } from "../registry.ts";
import { createExtensionStorage } from "../storage.ts";
import { FIXTURE_ICON, FIXTURE_PACKAGES, fixtureIndex } from "./fixtures.ts";
import { createIndexProvider, type IndexSource } from "./indexProvider.ts";
import {
  createExtensionInstaller,
  type InstallerNative,
  type PermissionRequest,
} from "./installer.ts";
import { createLocalMarketplaceProvider } from "./localProvider.ts";
import {
  createOpenVsxProvider,
  type OpenVsxNative,
  type OpenVsxRequest,
} from "./openVsxProvider.ts";
import { asInstalled, isOriginOf } from "./provenance.ts";
import {
  asRegistryTrust,
  describeRegistryTrust,
  registryRefusal,
  type IndexVerification,
  type RegistryTrust,
} from "./registryTrust.ts";
import { createMarketplaceService } from "./service.ts";
import { MARKETPLACE_AUTO_CHECK, MARKETPLACE_REGISTRY, MARKETPLACE_SOURCE } from "./setup.ts";
import { MarketplaceError } from "./types.ts";
import type { ExtensionMarketplaceProvider, ExtensionUpdate, MarketplaceVersion } from "./types.ts";
import { compareVersions, latestCompatible } from "./versions.ts";

const ROOT = "C:/data/extensions";
const REGISTRY = "https://registry.example.test/";
const OPEN_VSX = "https://open-vsx.org/";

function memoryStorage(): Storage {
  const data = new Map<string, string>();
  return {
    get length() {
      return data.size;
    },
    clear: () => data.clear(),
    getItem: (key) => data.get(key) ?? null,
    key: (index) => [...data.keys()][index] ?? null,
    removeItem: (key) => void data.delete(key),
    setItem: (key, value) => void data.set(key, String(value)),
  };
}

async function until(check: () => boolean, what: string) {
  for (let i = 0; i < 400; i++) {
    if (check()) return;
    await new Promise((resolve) => setTimeout(resolve, 2));
  }
  assert.fail(`timed out waiting for ${what}`);
}

// --- A cached index and the verification that came with it (EXT-20/22) --------------------------

const verification = (status: IndexVerification["status"]): IndexVerification => ({
  status,
  registryId: "example",
  keyId: null,
  sequence: null,
  issuedAt: null,
  expiresAt: null,
  sha256: "a".repeat(64),
  anchorsRevision: 3,
  recordWarning: null,
});

/** What one window knows of the registry's trust, as the window-wide store keeps it. */
function trustHolder() {
  let value: RegistryTrust | null = null;
  return {
    get: () => value,
    set: (trust: RegistryTrust) => {
      value = trust;
    },
  };
}

/**
 * A registry index source like Yavin's own: the native side verifies the index whenever it is
 * fetched, and the window records what it said. Only a fetch can learn it.
 */
function registrySource(
  trust: ReturnType<typeof trustHolder>,
  state: RegistryTrust,
  fetched: { count: number },
): IndexSource {
  return {
    id: "fake-registry",
    label: "Example Registry",
    location: REGISTRY,
    loadIndex: async () => {
      fetched.count++;
      trust.set(state);
      return JSON.stringify(fixtureIndex());
    },
    loadDocument: async () => "",
    loadIcon: async () => FIXTURE_ICON,
    packageSource: (version) => ({ kind: "file", path: `fixture:${version.package}` }),
    cachedState: () => trust.get(),
    restoreState: (value) => {
      const restored = value as RegistryTrust | null;
      if (!restored || typeof restored !== "object" || !("kind" in restored)) return false;
      trust.set(restored);
      return true;
    },
  };
}

test("a cached index is shown with the verification that came with it, never as if it were checked", async () => {
  const cache = memoryStorage();
  const fetched = { count: 0 };
  const unanchored: RegistryTrust = { kind: "checked", verification: verification("unanchored") };
  const first = trustHolder();
  const options = { cache, ttlMs: 60_000, now: () => 1000, platform: "win32" };
  await createIndexProvider(registrySource(first, unanchored, fetched), options).getCategories();
  assert.equal(fetched.count, 1);
  assert.equal(describeRegistryTrust(first.get())?.title, "Registry not verified");

  // The window is reloaded within the cache's hour: the index is not fetched again, so only
  // what was kept with it can say whether it was verified -- and Install must stay refused.
  const second = trustHolder();
  await createIndexProvider(registrySource(second, unanchored, fetched), options).getCategories();
  assert.equal(fetched.count, 1, "the cached index is used");
  assert.equal(describeRegistryTrust(second.get())?.title, "Registry not verified");
  assert.equal(registryRefusal(second.get(), true), "Registry not verified");
});

test("a cached index whose verification cannot be read is fetched again, not shown unchecked", async () => {
  const cache = memoryStorage();
  const fetched = { count: 0 };
  const verified: RegistryTrust = { kind: "checked", verification: verification("verified") };
  const options = { cache, ttlMs: 60_000, now: () => 1000, platform: "win32" };
  await createIndexProvider(registrySource(trustHolder(), verified, fetched), options).search({
    query: "",
    page: 0,
    pageSize: 5,
  });
  assert.equal(fetched.count, 1);
  const key = [...Array(cache.length).keys()]
    .map((i) => cache.key(i)!)
    .find((k) => k.startsWith("yavin.marketplace.index:"))!;
  const kept = JSON.parse(cache.getItem(key)!) as Record<string, unknown>;
  cache.setItem(key, JSON.stringify({ ...kept, state: "not a trust state" }));
  const third = trustHolder();
  await createIndexProvider(registrySource(third, verified, fetched), options).getCategories();
  assert.equal(fetched.count, 2, "fetched again rather than shown without its verification");
  assert.equal(describeRegistryTrust(third.get())?.installsCode, true);
});

test("a trust state kept with a cached index is read strictly, and an unknown status refuses", () => {
  const verified: RegistryTrust = { kind: "checked", verification: verification("verified") };
  assert.deepEqual(asRegistryTrust(JSON.parse(JSON.stringify(verified))), verified);
  assert.deepEqual(asRegistryTrust({ kind: "unreachable", error: "offline" }), {
    kind: "unreachable",
    error: "offline",
  });
  for (const junk of [
    null,
    "verified",
    {},
    { kind: "checked" },
    { kind: "checked", verification: { status: 7, sha256: "a" } },
    { kind: "unreachable" },
  ])
    assert.equal(asRegistryTrust(junk), null, JSON.stringify(junk));
  // A status a later Yavin wrote is kept as it is: it is described as not checked, which
  // refuses, rather than taken for a verified index.
  const later = asRegistryTrust({
    kind: "checked",
    verification: { ...verification("verified"), status: "somethingNew" },
  });
  assert.equal(describeRegistryTrust(later)?.installsCode, false);
});

// --- Update checks ------------------------------------------------------------------------------

/** A marketplace provider that only answers update checks; the rest is not asked for here. */
function updateProvider(
  id: string,
  checkForUpdates: () => Promise<ExtensionUpdate[]>,
): ExtensionMarketplaceProvider {
  const unused = (): never => {
    throw new Error(`${id} was asked for something this test does not use`);
  };
  return {
    id,
    label: id,
    offers: { categories: true, recommendations: true },
    search: unused,
    getExtension: unused,
    getVersions: unused,
    getCategories: unused,
    getRecommendations: unused,
    download: unused,
    checkForUpdates,
    getDocument: unused,
    getIcon: unused,
    refresh: () => {},
  };
}

function deferred<T>() {
  let settle!: (value: T) => void;
  const promise = new Promise<T>((resolve) => {
    settle = resolve;
  });
  return { promise, settle };
}

test("an update check still running when the marketplace changes publishes nothing under the new one", async () => {
  const pending = deferred<ExtensionUpdate[]>();
  const old = updateProvider("old", () => pending.promise);
  const service = createMarketplaceService(old);
  const check = service.checkForUpdates([{ id: "acme.updater", version: "1.0.0" }]);
  service.setProvider(updateProvider("new", async () => []));
  pending.settle([{ id: "acme.updater", installed: "1.0.0", available: "9.9.9" }]);
  await check;
  assert.equal(service.getSnapshot().providerId, "new");
  assert.deepEqual(
    service.getSnapshot().updates,
    {},
    "the old marketplace's answers are not shown",
  );
  assert.equal(service.getSnapshot().checkedAt, null);
});

test("FEXT-6.2 a marketplace says what it publishes at all, and changing it changes the answer", async () => {
  const { native } = fakeOpenVsx(() => new Error("NotFound: no such extension."));
  const openVsx = createOpenVsxProvider(OPEN_VSX, { native });
  // Open VSX has no category list endpoint and no recommendations at all. Answering with an
  // empty list said "none today"; the view then offered a filter with one entry and a section
  // that always read "nothing to recommend right now".
  assert.deepEqual(openVsx.offers, { categories: false, recommendations: false });
  assert.deepEqual(await openVsx.getCategories(), []);
  assert.deepEqual(await openVsx.getRecommendations({ installed: [] }), []);

  const registry = updateProvider("registry", async () => []);
  const service = createMarketplaceService(registry);
  assert.deepEqual(service.getSnapshot().providerOffers, {
    categories: true,
    recommendations: true,
  });
  service.setProvider(openVsx);
  assert.deepEqual(
    service.getSnapshot().providerOffers,
    { categories: false, recommendations: false },
    "the view learns of it with the rest of the change, in one snapshot",
  );
  assert.equal(service.getSnapshot().providerLabel, openVsx.label);
});

test("an older update check that resolves last does not replace the newer one's answers", async () => {
  const slow = deferred<ExtensionUpdate[]>();
  let call = 0;
  const service = createMarketplaceService(
    updateProvider("one", () => (++call === 1 ? slow.promise : Promise.resolve([]))),
  );
  const first = service.checkForUpdates([{ id: "acme.updater", version: "1.0.0" }]);
  await service.checkForUpdates([{ id: "acme.updater", version: "1.0.0" }]);
  slow.settle([{ id: "acme.updater", installed: "1.0.0", available: "9.9.9" }]);
  await first;
  assert.deepEqual(service.getSnapshot().updates, {});
});

test("an update is offered only from where the installed copy came from", async () => {
  const provider = createLocalMarketplaceProvider();
  const installed = { id: "acme.updater", version: "1.0.0" };
  const update = [{ id: "acme.updater", installed: "1.0.0", available: "1.1.0" }];
  // Installed from Open VSX: a same-id entry in this registry is not a newer version of it.
  assert.deepEqual(
    await provider.checkForUpdates([
      { ...installed, origin: { kind: "openvsx", location: OPEN_VSX } },
    ]),
    [],
  );
  // Installed from another registry: likewise.
  assert.deepEqual(
    await provider.checkForUpdates([
      { ...installed, origin: { kind: "registry", location: REGISTRY } },
    ]),
    [],
  );
  // Installed from this one, from a file, or with nothing on record: offered.
  assert.deepEqual(
    await provider.checkForUpdates([
      { ...installed, origin: { kind: "registry", location: "memory" } },
    ]),
    update,
  );
  assert.deepEqual(
    await provider.checkForUpdates([{ ...installed, origin: { kind: "file", location: null } }]),
    update,
  );
  assert.deepEqual(await provider.checkForUpdates([installed]), update);
});

/** An Open VSX extension record, as open-vsx.org serves it (the fields this test needs). */
const record = () => ({
  namespace: "redhat",
  name: "vscode-yaml",
  version: "1.15.0",
  displayName: "YAML",
  description: "YAML Language Support",
  timestamp: "2026-10-17T08:13:21.098214Z",
  engines: { vscode: "^1.91.0" },
  categories: ["Programming Languages"],
  files: { download: `${OPEN_VSX}api/redhat/vscode-yaml/1.15.0/file/x.vsix` },
  allVersions: { latest: "x", "1.15.0": "x", "1.14.2": "x" },
});

function fakeOpenVsx(answer: (request: OpenVsxRequest) => unknown) {
  const requests: OpenVsxRequest[] = [];
  const native: OpenVsxNative = {
    async request(_registryUrl, request) {
      requests.push(request);
      const value = answer(request);
      if (value instanceof Error) throw value;
      return typeof value === "string" ? value : JSON.stringify(value);
    },
    async icon() {
      return FIXTURE_ICON;
    },
  };
  return { native, requests };
}

test("an extension installed from Open VSX is offered the newer version Open VSX has", async () => {
  const { native, requests } = fakeOpenVsx((request) =>
    request.kind === "extension" && request.name === "vscode-yaml"
      ? record()
      : new Error("NotFound: no such extension."),
  );
  const provider = createOpenVsxProvider(OPEN_VSX, { native });
  assert.deepEqual(
    await provider.checkForUpdates([
      {
        id: "redhat.vscode-yaml",
        version: "1.14.2",
        origin: { kind: "openvsx", location: OPEN_VSX },
      },
      // Nothing is offered for a copy that came from somewhere else, or is no longer published.
      { id: "acme.updater", version: "1.0.0", origin: { kind: "registry", location: REGISTRY } },
      { id: "acme.gone", version: "1.0.0", origin: { kind: "openvsx", location: OPEN_VSX } },
    ]),
    [{ id: "redhat.vscode-yaml", installed: "1.14.2", available: "1.15.0" }],
  );
  assert.deepEqual(
    requests.map((request) => ("name" in request ? request.name : request.kind)),
    ["vscode-yaml", "gone"],
    "only the copies installed from this registry are asked about",
  );
});

test("where a copy came from is matched however its address is written", () => {
  assert.ok(isOriginOf("https://Open-VSX.org", { kind: "openvsx", location: OPEN_VSX }));
  assert.ok(!isOriginOf("https://mirror.example.test/", { kind: "openvsx", location: OPEN_VSX }));
  assert.ok(isOriginOf(null, { kind: "unknown", location: null }), "nothing on record");
  assert.deepEqual(
    asInstalled({
      id: "acme.hello",
      manifest: { version: "1.0.0" },
      provenance: { kind: "registry", location: REGISTRY },
    }),
    { id: "acme.hello", version: "1.0.0", origin: { kind: "registry", location: REGISTRY } },
  );
});

test("versions are ordered by pre-release precedence, so rc.10 is newer than rc.9", () => {
  assert.ok(compareVersions("1.0.0-rc.10", "1.0.0-rc.9") > 0);
  const versions: MarketplaceVersion[] = [
    { version: "1.0.0-rc.9", engines: { yavin: "^2.0.0" } },
    { version: "1.0.0-rc.10", engines: { yavin: "^2.0.0" } },
  ];
  assert.equal(
    latestCompatible({ versions }, { api: "2.1.0", platform: "win32" })?.version,
    "1.0.0-rc.10",
  );
});

test("the Marketplace setting says what Yavin does with an Open VSX extension today", () => {
  assert.doesNotMatch(MARKETPLACE_SOURCE.description, /cannot install/);
  assert.match(MARKETPLACE_SOURCE.description, /install/i);
});

test("FEXT-6.1 the marketplace settings describe what they actually decide", () => {
  // The registry address stopped being "the registry to use" when the Marketplace setting
  // arrived: it decides nothing while Open VSX is the marketplace being browsed.
  assert.match(MARKETPLACE_REGISTRY.description, /Yavin Extensions/);
  assert.match(
    MARKETPLACE_SOURCE.description,
    /Extensions view browses/,
    "and the setting it defers to is the one that says what is browsed",
  );
  // An update check asks the marketplace a copy came from (EXT-22), so "check the marketplace
  // for updates of installed extensions" promised more than it does: a copy from the other
  // marketplace is not checked at all while this one is selected.
  assert.match(MARKETPLACE_AUTO_CHECK.description, /came from it/);
  assert.match(MARKETPLACE_AUTO_CHECK.description, /never installed without you/);
});

// --- Two installs that each need a permission review (EXT-07) -----------------------------------

/**
 * The window's one dialog slot, as App.tsx has it: a new dialog replaces the one open, and a
 * dialog that was replaced counts as a cancel (AppDialog) -- which used to end the first
 * install as "Cancelled" with nothing said.
 */
function dialogSlot() {
  let open: ((answer: readonly string[] | null) => void) | null = null;
  const shown: string[] = [];
  return {
    shown,
    ask(request: PermissionRequest) {
      open?.(null);
      shown.push(`${request.id} ${request.version}`);
      return new Promise<readonly string[] | null>((resolve) => {
        open = resolve;
      });
    },
    /** The user dismisses the dialog that is open: Escape, Cancel, or the backdrop. */
    dismiss() {
      const resolve = open;
      open = null;
      resolve?.(null);
    },
    /** The user picks "Install without allowing" on the dialog that is open. */
    answer() {
      const resolve = open;
      open = null;
      resolve?.([]);
    },
  };
}

/** The installer with only the native side faked; every package asks to be allowed something. */
function installerSetup() {
  const storage = memoryStorage();
  const settings = createSettingsRegistry([], storage);
  const registry = createExtensionRegistry({ settings, storage });
  const service = createMarketplaceService(createLocalMarketplaceProvider(), {
    platform: "win32",
  });
  const staged = new Map<string, { id: string; manifest: Record<string, unknown> }>();
  let token = 0;
  const io: InstallerNative = {
    async stage(source, id) {
      if (source.kind !== "file") throw new Error("InvalidRequest: test packages only");
      const pkg = FIXTURE_PACKAGES[source.path.slice("fixture:".length)];
      const manifest = {
        ...pkg.manifest,
        permissions: { version: 1, request: ["workspace.fs.read"] },
      };
      const t = `t${++token}`;
      staged.set(t, { id, manifest });
      return { token: t, manifest: JSON.stringify(manifest) };
    },
    async commit(t, id) {
      staged.delete(t);
      return { folder: `${ROOT}/${id}`, replaced: false };
    },
    async finish() {},
    async discard(t) {
      staged.delete(t);
    },
    async uninstall() {
      return ROOT;
    },
  };
  const slot = dialogSlot();
  const installer = createExtensionInstaller({
    service,
    registry,
    storage: createExtensionStorage(storage),
    root: () => ROOT,
    rediscover: async () => {},
    native: io,
    consent: (request) => slot.ask(request),
  });
  return { installer, registry, slot };
}

test("two installs that each need a permission review are reviewed in turn, and both install", async () => {
  const { installer, registry, slot } = installerSetup();
  const first = installer.install("acme.python-tools");
  const second = installer.install("acme.docker-tools");
  // Both installs wait for their review; only one dialog is ever open.
  await until(
    () =>
      Object.values(installer.getSnapshot().operations).filter(
        (operation) => operation.phase === "reviewing",
      ).length === 2,
    "both installs waiting for a review",
  );
  assert.equal(slot.shown.length, 1, "the second review does not replace the first");
  slot.answer();
  await until(() => slot.shown.length === 2, "the second review");
  slot.answer();
  await Promise.all([first, second]);
  assert.deepEqual(slot.shown, ["acme.python-tools 1.2.0", "acme.docker-tools 0.9.1"]);
  assert.ok(registry.get("acme.python-tools"), "the first install completed");
  assert.ok(registry.get("acme.docker-tools"), "the second install completed");
  assert.deepEqual(installer.getSnapshot().failures, {});
});

test("FEXT-6.3 a review the user dismisses still refuses the install, and says nothing about it", async () => {
  const { installer, registry, slot } = installerSetup();
  const install = installer.install("acme.python-tools");
  await until(() => slot.shown.length === 1, "the review");

  // Escape, Cancel or the backdrop: the user's answer, now that nothing else can arrive and
  // dismiss the review for them (FEXT-6.3, `dialogQueue.ts`).
  slot.dismiss();
  await assert.rejects(install, (e: MarketplaceError) => e.code === "Cancelled");
  assert.equal(registry.get("acme.python-tools"), undefined, "nothing was installed");
  // A cancelled install is the user's doing, so it is not reported back to them as a failure.
  assert.deepEqual(installer.getSnapshot().failures, {});
  assert.deepEqual(installer.getSnapshot().operations, {}, "and it is no longer in progress");
});
