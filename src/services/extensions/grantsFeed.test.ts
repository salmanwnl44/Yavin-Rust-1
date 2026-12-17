// WS-6.4 / #719: a capability granted or revoked in another window reaches this one.
//
// `grants` is the third of `SHARED_STORES`. The native side watches the file and emits
// `shared-store-changed` for it, and `asSharedStoreChange` accepts the name -- and until this
// change it reached nobody: `App.tsx` subscribed `session` and `trust` only. So a capability
// revoked in another window stayed on screen here until this window next had its own reason to
// read the grants file.
//
// Two halves are tested here, because the gap was between them rather than inside either:
//
//  1. `refreshWhenWritten` fires for `grants` and not for the other stores. The same shape as
//     `session.test.ts`'s sibling test, which is what #719 asked for.
//  2. `refreshGrants` actually carries a revocation through to the registry. Nothing proved this
//     before: rediscovery registers copies and never reads `permissions.granted` back out, so
//     `refreshGrants` is the only path a revocation has, and it had no test of its own.
//
// What is NOT tested here is the one line in `services/workspaces.ts` that composes the two, for
// the same reason as the inventory feed in #454: it runs at module scope under `isTauri()`, which
// is false under `node --test`. The composition is one call with both arguments named.
//
// Measured, so the reader knows which of these is load-bearing: gutting `refreshGrants`'s
// `setGrants` call fails the second and third tests and **not the first** -- the first exercises
// `refreshWhenWritten`, which was never the broken half. It is here because #719 asked for the
// sibling of `session.test.ts`'s test, and because a future change that dropped `grants` from
// `SHARED_STORES` would fail it. The revocation tests are what prove the gap is closed.

import assert from "node:assert/strict";
import test from "node:test";
import { refreshWhenWritten } from "../native.ts";
import type { SharedStore } from "../native.ts";
import { refreshGrants } from "./discovery.ts";
import type { Listing } from "./discovery.ts";
import { createExtensionRegistry } from "./registry.ts";
import { createSettingsRegistry } from "../settings/settings.ts";

/** A manifest for an extension with code, which is what carries grants. */
const manifest = (id: string) => {
  const [publisher, name] = id.split(".");
  return {
    publisher,
    name,
    version: "1.0.0",
    engines: { yavin: "^2.0.0" },
    main: "extension.js",
  };
};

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

function registryWith(id: string) {
  const storage = memoryStorage();
  const settings = createSettingsRegistry([], storage);
  const registry = createExtensionRegistry({ settings, storage });
  registry.add(manifest(id), { kind: "folder", path: `C:/x/${id}` }, `C:/x/${id}`);
  return registry;
}

/** Everything the extension in these tests asks for; what it is *allowed* is what varies. */
const ASKED = ["documents.read", "terminal.run"];

/**
 * A whole `Listing` holding one entry, as the native side reports it.
 *
 * `requested` stays the full set while `granted` varies, because that is what a revocation
 * actually looks like: the manifest still asks for the capability, the inventory no longer
 * allows it. A fixture that shrank both would not be one.
 */
const listing = (id: string, granted: string[]): Listing => ({
  root: "C:/x",
  skipped: 0,
  disabled: [],
  extensions: [
    {
      folder: `C:/x/${id}`,
      id,
      error: null,
      manifest: JSON.stringify(manifest(id)),
      permissions: { legacy: false, requested: ASKED, granted, previous: null },
      signature: null,
    },
  ],
});

test("#719 a grants change re-reads the grants, and another store's change does not", async () => {
  // Standing in for the native side, and starting as the failure so a helper that never
  // subscribed is a thrown error rather than a quietly passing test.
  let fire: (store: SharedStore) => void = () => {
    throw new Error("nothing subscribed to the event");
  };
  let stopped = false;
  const subscribe = (handler: (store: SharedStore) => void) => {
    fire = handler;
    return () => {
      stopped = true;
    };
  };

  let reads = 0;
  const read = async () => void reads++;
  const stop = refreshWhenWritten("grants", read, () => {}, subscribe);

  fire("grants");
  // The read is a promise, so the refresh lands on a later turn, as it does in the window.
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(reads, 1, "the grants were read again");

  // The two stores that have their own subscribers are not this one's business.
  fire("session");
  fire("trust");
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(reads, 1, "and nothing else re-read them");

  stop();
  assert.ok(stopped, "and it unsubscribes");
});

test("#719 a revocation written by another window reaches the registry", async () => {
  const registry = registryWith("acme.hello");

  // What this window last saw: the extension may read documents.
  await refreshGrants(registry, async () => listing("acme.hello", ["documents.read"]));
  const before = registry.get("acme.hello");
  assert.deepEqual(
    before && "grants" in before ? before.grants.granted : null,
    ["documents.read"],
    "the grant is shown",
  );

  // Another window revokes it. This is the read the feed performs on the event.
  await refreshGrants(registry, async () => listing("acme.hello", []));
  const after = registry.get("acme.hello");
  assert.deepEqual(
    after && "grants" in after ? after.grants.granted : null,
    [],
    "and the revocation is what the window now shows",
  );
});

test("#719 a grant added by another window reaches the registry too", async () => {
  // The same path in the other direction: an allowance decided elsewhere should appear here,
  // not only a withdrawal. Both go through `permissions.granted`, so one test could have stood
  // for both -- but a feed that only ever subtracted would pass the revocation test alone.
  const registry = registryWith("acme.hello");
  await refreshGrants(registry, async () => listing("acme.hello", []));
  await refreshGrants(registry, async () =>
    listing("acme.hello", ["documents.read", "terminal.run"]),
  );
  const entry = registry.get("acme.hello");
  assert.deepEqual(entry && "grants" in entry ? entry.grants.granted : null, [
    "documents.read",
    "terminal.run",
  ]);
});
