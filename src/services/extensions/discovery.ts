/**
 * Installed extensions (IDE-07, EXT-02): what the native extension inventory lists
 * (`src-tauri/src/extension_service.rs`), registered. The inventory has already chosen one copy
 * per id -- an installed copy over a development sample -- so each id arrives once, with the
 * copies it shadows; the extension host loads code only from the folder listed here.
 */
import { inventoryState, inventoryStateOf, type SetAside } from "./inventoryState.ts";
import {
  native,
  type NativeIntegrity,
  type NativePermissions,
  type NativeProvenance,
  type NativeReplaced,
  type NativeSignature,
} from "../native.ts";
import {
  DISABLED_KEY,
  readStoredDisabled,
  type ExtensionRegistry,
  type RegisteredExtension,
} from "./registry.ts";
import { profileStore, type ProfilesView } from "./profiles.ts";

export interface DiscoveryReport {
  root: string | null;
  registered: number;
  rejected: number;
  timeMs: number;
}

export interface ListedExtension {
  id?: string | null;
  folder: string;
  manifest: string | null;
  error: string | null;
  shadowed?: { folder: string; version: string | null; reason: string }[];
  /** What the inventory allows this copy (EXT-07). */
  permissions?: NativePermissions | null;
  /** What its package's signature was found to be when installed (EXT-09). */
  signature?: NativeSignature | null;
  /** Whether its files are the package's (EXT-17). */
  integrity?: NativeIntegrity | null;
  /** The copy its intact previous one replaced (EXT-17). */
  replaced?: NativeReplaced | null;
  /** Where the copy in use came from (EXT-22). */
  provenance?: NativeProvenance | null;
}

export interface Listing {
  root: string;
  extensions: ListedExtension[];
  skipped: number;
  /** The inventory's disabled ids (absent: this window's storage keeps them). */
  disabled?: string[];
  /** The extension profiles (EXT-13). */
  profiles?: ProfilesView;
  /** An inventory an older Yavin set aside, offered back (EXT-21). */
  setAside?: SetAside | null;
}

/**
 * The window's first discovery, once however often it is asked for (a development build mounts
 * the window's effects twice): every later one is a Reload, `rediscoverExtensions`.
 */
let first: Promise<DiscoveryReport> | null = null;
export const discoverInstalledOnce = (registry: ExtensionRegistry) =>
  (first ??= discoverExtensions(registry));

/**
 * What makes one listed copy the same copy as the one already registered (FEXT-2.2).
 *
 * Its id, its version, where it was found, and which bytes those are -- the package's digest and
 * the verdict on its files. A copy whose digest is the same is the copy that is already running:
 * re-registering it would make the host see a new entry and stop the extension, which is why a
 * Reload used to restart everything installed rather than what had changed.
 */
const sameCopy = (one: Listing["extensions"][number], already: RegisteredExtension | undefined) =>
  already !== undefined &&
  already.source.kind === "folder" &&
  already.source.path === one.folder &&
  already.manifest.version === versionOf(one.manifest) &&
  already.integrity?.state === (one.integrity?.state ?? undefined) &&
  (already.provenance?.sha256 ?? null) === (one.provenance?.sha256 ?? null);

/** A listed manifest's version without registering it; `null` when it cannot be read. */
const versionOf = (manifest: string | null): string | null => {
  if (manifest === null) return null;
  try {
    const value: unknown = JSON.parse(manifest);
    const version = (value as { version?: unknown }).version;
    return typeof version === "string" ? version : null;
  } catch {
    return null;
  }
};

/**
 * Discovery again (Reload): what changed changes, and nothing else (FEXT-2.2).
 *
 * It used to forget every installed extension and then re-discover. Two things came of that.
 * A listing that failed -- the native side busy, an inventory that could not be read -- left the
 * window with no extensions at all, because they had already been removed by the time the
 * failure arrived. And on success, every extension was a new registry entry, so the host stopped
 * and started all of them: a Reload to pick up one new extension restarted the other twenty.
 *
 * The listing is read first now, and only then is anything changed.
 */
export async function rediscoverExtensions(
  registry: ExtensionRegistry,
  list: Parameters<typeof discoverExtensions>[1] = nativeList,
): Promise<DiscoveryReport> {
  // Read first: a listing that fails changes nothing at all.
  const found = await list();
  const before = registry.getSnapshot().extensions.filter((one) => one.source.kind === "folder");
  const listed = new Set(found.extensions.map((one) => one.id).filter((id): id is string => !!id));
  // What is unchanged keeps the entry it has, so the host sees no change and leaves it running.
  const unchanged = new Set(
    found.extensions
      .filter(
        (one) =>
          one.id &&
          sameCopy(
            one,
            before.find((had) => had.id === one.id),
          ),
      )
      .map((one) => one.id as string),
  );
  return registry.batch(async () => {
    for (const one of before)
      // Gone from the listing, or there but not the same copy: the entry it has is not the one
      // the listing describes, so it goes and the listing's is registered below. A new entry is
      // what tells the host to stop the old version, which is right when the version changed.
      if (!listed.has(one.id) || !unchanged.has(one.id)) registry.remove(one.id);
    registry.clearRejected();
    return discoverExtensions(
      registry,
      async () => ({
        ...found,
        extensions: found.extensions.filter((one) => !one.id || !unchanged.has(one.id)),
      }),
      unchanged.size,
    );
  });
}

/**
 * Yavin's own extensions folder, as the last discovery reported it: what the marketplace
 * installs into and may uninstall from (IDE-09). Extensions found elsewhere (a development
 * build's repository samples) are not removable.
 */
let userRoot: string | null = null;
export const installedRoot = () => userRoot;

const windowStorage = () => {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
};

/**
 * The native listing. The first one brings this window's IDE-07 disabled list into the
 * inventory (it is imported once); once that succeeded, the window's copy is removed.
 */
async function nativeList(): Promise<Listing> {
  const storage = windowStorage();
  const legacyDisabled = readStoredDisabled(storage);
  let listing: Listing;
  try {
    listing = await native("extensions_list", { legacyDisabled });
  } catch (error) {
    // EXT-21: said in the Extensions view, with what to do -- never just an empty list.
    inventoryState.set(inventoryStateOf(error));
    throw error;
  }
  inventoryState.set({ kind: "ok", root: listing.root, setAside: listing.setAside ?? null });
  try {
    storage?.removeItem(DISABLED_KEY);
  } catch {
    /* Blocked: the inventory ignores it from now on anyway. */
  }
  return listing;
}

/**
 * The grants the inventory holds now, for every registered extension (EXT-07): after an
 * install or update, whose new copy starts with none -- and what each copy's signature was
 * found to be (EXT-09).
 */
export async function refreshGrants(
  registry: ExtensionRegistry,
  list: () => Promise<Listing> = nativeList,
): Promise<void> {
  const found = await list();
  for (const one of found.extensions)
    if (one.id && one.error === null && registry.get(one.id)) {
      if (one.permissions)
        registry.setGrants(one.id, {
          granted: one.permissions.granted,
          previous: one.permissions.previous,
        });
      registry.setSignature(one.id, one.signature ?? null);
      registry.setIntegrity(
        one.id,
        one.integrity ?? null,
        one.replaced ?? null,
        one.provenance ?? null,
      );
    }
}

export async function discoverExtensions(
  registry: ExtensionRegistry,
  list: () => Promise<Listing> = nativeList,
  /** Already registered and unchanged (FEXT-2.2): counted as registered, not registered again. */
  kept = 0,
): Promise<DiscoveryReport> {
  const started = performance.now();
  const found = await list();
  userRoot = found.root;
  if (found.disabled) registry.setDisabled(found.disabled);
  if (found.profiles) profileStore.set(found.profiles);
  let registered = kept;
  let rejected = 0;
  for (const one of found.extensions) {
    let parsed: unknown = undefined;
    // The inventory's verdict comes first: a copy it cannot use is never registered.
    if (one.manifest !== null && one.error === null)
      try {
        parsed = JSON.parse(one.manifest);
      } catch (error) {
        parsed = undefined;
        one.error = `Its manifest is not JSON: ${(error as Error).message}`;
      }
    if (parsed === undefined) {
      registry.reject(one.folder, one.error ?? "Its manifest could not be read.", one.id ?? null);
      rejected++;
      continue;
    }
    // What the inventory allows this very copy (EXT-07), before it is registered.
    if (one.id && one.permissions)
      registry.setGrants(one.id, {
        granted: one.permissions.granted,
        previous: one.permissions.previous,
      });
    // And what its signature was found to be (EXT-09): only the native side says so.
    if (one.id) registry.setSignature(one.id, one.signature ?? null);
    // And what is known of its files (EXT-17): again only the native side says so.
    if (one.id)
      registry.setIntegrity(
        one.id,
        one.integrity ?? null,
        one.replaced ?? null,
        one.provenance ?? null,
      );
    const result = registry.add(
      parsed,
      { kind: "folder", path: one.folder },
      one.folder,
      one.shadowed ?? [],
    );
    if ("manifest" in result) registered++;
    else rejected++;
  }
  return {
    root: found.root,
    registered,
    rejected,
    timeMs: Math.round(performance.now() - started),
  };
}
