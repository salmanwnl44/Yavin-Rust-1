/**
 * ExtensionInstaller (IDE-09): marketplace package → Yavin's extensions folder → the
 * ExtensionRegistry. It never runs extension code: an installed extension activates in the
 * workspace's extension host, lazily, like any other.
 *
 * Install / update:
 *   1. the version: the newest this Yavin can run (or the one asked for), checked for
 *      compatibility -- an incompatible version is never downloaded;
 *   2. the provider names the package; the native side downloads it over HTTPS, checks its size
 *      and SHA-256 against the index, validates the archive (paths, links, sizes) and unpacks it
 *      into a staging folder (`extensions_stage`);
 *   3. its manifest is validated here (`readManifest`: schema, identity, the extension API) and
 *      must be the extension and version asked for;
 *   4. only then is the installed version, if any, taken out of the registry (its host stops it)
 *      and the new folder put in place, the old one kept aside (`extensions_commit`);
 *   5. the new one is registered; if that fails, the old folder is moved back and the registry
 *      re-read (rollback); if it succeeds, the old folder is deleted (`extensions_finish`).
 *
 * Permissions (EXT-07): a package that declares capabilities is reviewed before it is put in
 * place (`consent`): the user allows what they choose, or nothing, or cancels the install. What
 * they allowed is granted -- natively, for the new copy -- once it is installed; an update is
 * granted nothing of what the version before it had. A legacy package (no declaration) is not
 * asked about here: its page says what it may need, and nothing is allowed until the user does.
 *
 * Uninstall: out of the registry (its host stops it) with its disabled state, then its folder
 * deleted -- its stored state only if the user chooses.
 *
 * The native side is the authority throughout (EXT-02, `extension_service.rs`): it serializes
 * operations per extension, re-reads the staged manifest at commit, and records every step in
 * its inventory; the checks here are the renderer's own validation, not a safety boundary.
 */
import { native } from "../../native.ts";
import { readManifest } from "../manifest.ts";
import type { ExtensionRegistry, RegisteredExtension } from "../registry.ts";
import type { ExtensionStorage } from "../storage.ts";
import type { ExtensionMarketplaceService } from "./service.ts";
import { MarketplaceError, marketplaceErrorOf, type PackageSource } from "./types.ts";

export type OperationPhase =
  | "downloading"
  | "verifying"
  /** Waiting for the user to review what the package asks to be allowed (EXT-07). */
  | "reviewing"
  | "installing"
  | "removing";

export interface Operation {
  kind: "install" | "update" | "uninstall";
  phase: OperationPhase;
  version: string | null;
}

export interface InstallerSnapshot {
  operations: Readonly<Record<string, Operation>>;
  /** The last failure per extension, until it is tried again. */
  failures: Readonly<Record<string, MarketplaceError>>;
}

/** The native installation commands (a test supplies its own). */
export interface InstallerNative {
  stage(
    source: PackageSource,
    expectedId: string,
    expectedVersion: string,
  ): Promise<{ token: string; manifest: string }>;
  commit(token: string, id: string): Promise<{ folder: string; replaced: boolean }>;
  finish(token: string, id: string, keep: boolean): Promise<void>;
  discard(token: string): Promise<void>;
  /** `force` (EXT-5.2): remove it even though enabled extensions still require it. */
  uninstall(id: string, force?: boolean): Promise<string>;
}

/** What a package asks to be allowed, for the user to review before it installs (EXT-07). */
export interface PermissionRequest {
  id: string;
  name: string;
  version: string;
  requested: readonly string[];
  /** What the installed version (if any) was allowed: shown, never carried over. */
  previous: { version: string; granted: readonly string[] } | null;
}

export const nativeInstaller: InstallerNative = {
  stage: (source, expectedId, expectedVersion) =>
    native("extensions_stage", { source, expectedId, expectedVersion }),
  commit: (token, id) => native("extensions_commit", { token, id }),
  finish: (token, id, keep) => native("extensions_finish", { token, id, keep }),
  discard: (token) => native("extensions_discard", { token }),
  uninstall: (id, force) => native("extensions_uninstall", { id, force }),
};

const normal = (path: string) => path.replaceAll("\\", "/").replace(/\/+$/, "").toLowerCase();

/**
 * One permission review at a time, in the order they were asked for (EXT-07): the window has
 * one dialog, so a second review would replace the first's and a replaced dialog counts as a
 * cancel. Each waits its turn instead; a review that fails does not hold up the ones behind it.
 */
function reviewQueue() {
  let last: Promise<unknown> = Promise.resolve();
  return <T>(ask: () => Promise<T>): Promise<T> => {
    const mine = last.then(ask);
    last = mine.catch(() => undefined);
    return mine;
  };
}

export function createExtensionInstaller(options: {
  service: ExtensionMarketplaceService;
  registry: ExtensionRegistry;
  storage: ExtensionStorage;
  /** Yavin's own extensions folder (what discovery reported), or null before discovery. */
  root: () => string | null;
  /**
   * Re-reads the installed extensions from disk (a rollback's last resort).
   *
   * Since FEXT-2.2 this is a delta against what is already registered, not a clear-and-rebuild,
   * so it is safe on the install rollback path below -- it does not take the running
   * extensions' entries out from under the host. Keep it that way.
   */
  rediscover: () => Promise<unknown>;
  /**
   * Makes the live host agree with the registry (FEXT-3.2): `manager.reconcile`.
   *
   * Called before an extension's files are removed, so the host retires the running instance
   * and `clearContributions` closes its webviews, providers and views while the code is still
   * there to be unloaded. Absent in windows with no host (the installer runs without one).
   */
  reconcile?: () => Promise<unknown>;
  native?: InstallerNative;
  /**
   * Asks the user what of a package's requested capabilities to allow (EXT-07): the ones to
   * allow (maybe none), or null to cancel the install. Without it nothing is allowed.
   */
  consent?: (request: PermissionRequest) => Promise<readonly string[] | null>;
  /** Re-reads what the native inventory allows each extension (after an install). */
  refreshGrants?: () => Promise<unknown>;
}) {
  const io = options.native ?? nativeInstaller;
  const review = reviewQueue();
  const listeners = new Set<() => void>();
  let snapshot: InstallerSnapshot = { operations: {}, failures: {} };
  const publish = (next: Partial<InstallerSnapshot>) => {
    snapshot = { ...snapshot, ...next };
    for (const listener of [...listeners]) {
      try {
        listener();
      } catch {
        /* One listener's failure is not the others'. */
      }
    }
  };
  const begin = (id: string, operation: Operation) => {
    if (snapshot.operations[id])
      throw new MarketplaceError(
        "Busy",
        `${id} is already being ${snapshot.operations[id].kind === "uninstall" ? "uninstalled" : "installed"}.`,
      );
    const { [id]: _cleared, ...failures } = snapshot.failures;
    void _cleared;
    publish({ operations: { ...snapshot.operations, [id]: operation }, failures });
  };
  const phase = (id: string, next: OperationPhase) =>
    publish({
      operations: { ...snapshot.operations, [id]: { ...snapshot.operations[id], phase: next } },
    });
  const end = (id: string, failure: MarketplaceError | null) => {
    const { [id]: _done, ...operations } = snapshot.operations;
    void _done;
    publish({
      operations,
      failures: failure ? { ...snapshot.failures, [id]: failure } : snapshot.failures,
    });
  };

  /** Whether `entry` is in Yavin's own extensions folder (and so may be uninstalled). */
  const removable = (entry: RegisteredExtension) => {
    const root = options.root();
    return !!root && normal(entry.source.path).startsWith(`${normal(root)}/`);
  };

  async function install(id: string, wanted?: string) {
    const existing = options.registry.get(id);
    const kind = existing ? "update" : "install";
    begin(id, { kind, phase: "downloading", version: wanted ?? null });
    let name = id;
    try {
      const extension = await options.service.getExtension(id);
      name = extension.displayName;
      const version = wanted ?? options.service.latestCompatible(extension)?.version;
      if (!version) {
        const why = options.service.compatibility(extension);
        throw new MarketplaceError(
          "Incompatible",
          why.reasons[0] ?? `${name} cannot run in this Yavin.`,
          why.reasons.join(" "),
        );
      }
      const compatibility = options.service.compatibility(extension, version);
      if (!compatibility.compatible)
        throw new MarketplaceError(
          "Incompatible",
          compatibility.reasons[0],
          compatibility.reasons.join(" "),
        );
      publish({
        operations: { ...snapshot.operations, [id]: { kind, phase: "downloading", version } },
      });
      const pkg = await options.service.download(id, version);
      phase(id, "verifying");
      const staged = await io.stage(pkg.source, id, version).catch((error) => {
        throw marketplaceErrorOf(error, "InstallFailed", name);
      });
      let raw: unknown;
      try {
        raw = JSON.parse(staged.manifest);
      } catch {
        await io.discard(staged.token).catch(() => undefined);
        throw new MarketplaceError(
          "InvalidPackage",
          `${name} is not a valid extension package.`,
          "Its manifest is not JSON.",
        );
      }
      const read = readManifest(raw);
      const problems = read.ok
        ? [
            ...(read.manifest.id !== id ? [`It is ${read.manifest.id}, not ${id}.`] : []),
            ...(read.manifest.version !== version
              ? [`It is version ${read.manifest.version}, not ${version}.`]
              : []),
          ]
        : read.problems
            .filter((p) => p.severity === "error")
            .map((p) => (p.field ? `${p.field}: ${p.message}` : p.message));
      if (problems.length) {
        await io.discard(staged.token).catch(() => undefined);
        throw new MarketplaceError(
          read.ok ? "ManifestMismatch" : "InvalidPackage",
          `Could not install ${name}: its package is not valid.`,
          problems.join(" "),
        );
      }
      // Its dependencies must be installed: an extension that cannot run is never installed.
      // (One that is installed but disabled can be enabled: the extension then says so.)
      const missing = read.ok
        ? read.manifest.dependencies.filter((dependency) => !options.registry.get(dependency))
        : [];
      if (missing.length) {
        await io.discard(staged.token).catch(() => undefined);
        throw new MarketplaceError(
          "Incompatible",
          `${name} needs ${missing.join(", ")}, which ${missing.length > 1 ? "are" : "is"} not installed. Install ${missing.length > 1 ? "them" : "it"} first.`,
          `Missing dependencies: ${missing.join(", ")}.`,
        );
      }

      // What it asks to be allowed (EXT-07), reviewed before it is put in place. One review at
      // a time: the window shows one dialog, and a second install's review would replace the
      // first's, which counts as a cancel -- so the first install ended as cancelled, with
      // nothing said. An install whose turn has not come says it is waiting for the review.
      //
      // Two things keep that true now: this queue, so a second install does not ask until the
      // first is answered, and the window's dialog queue (FEXT-6.3, `services/dialogQueue.ts`),
      // so nothing else -- a save prompt, a git confirmation -- can arrive and dismiss a review
      // the user has not read. A `null` answer is therefore the user's, and only theirs.
      const wants =
        read.ok && !read.manifest.permissions.legacy ? read.manifest.permissions.requested : [];
      let allow: readonly string[] = [];
      if (wants.length && options.consent) {
        phase(id, "reviewing");
        const answer = await review(() =>
          options.consent!({
            id,
            name,
            version,
            requested: wants,
            previous: existing?.grants.granted.length
              ? { version: existing.manifest.version, granted: existing.grants.granted }
              : (existing?.grants.previous ?? null),
          }),
        );
        if (answer === null) {
          await io.discard(staged.token).catch(() => undefined);
          throw new MarketplaceError("Cancelled", `${name} was not installed.`);
        }
        allow = answer.filter((one) => wants.includes(one));
      }

      phase(id, "installing");
      // The new folder goes in place (the working one kept aside); the registry changes only
      // after that, in one step -- an installed extension never disappears in between.
      let committed: { folder: string; replaced: boolean };
      try {
        committed = await io.commit(staged.token, id);
      } catch (error) {
        await io.discard(staged.token).catch(() => undefined);
        throw marketplaceErrorOf(error, "InstallFailed", name);
      }
      const source = { kind: "folder" as const, path: committed.folder };
      const added = options.registry.get(id)
        ? options.registry.replace(id, raw, source, committed.folder)
        : options.registry.add(raw, source, committed.folder);
      if (!("manifest" in added)) {
        await io.finish(staged.token, id, false).catch(() => undefined);
        await options.rediscover().catch(() => undefined);
        throw new MarketplaceError(
          "InstallFailed",
          `Could not install ${name}; the previous state was restored.`,
          added.problems.join(" "),
        );
      }
      await io.finish(staged.token, id, true).catch(() => undefined);
      options.service.settled(id);
      // The new copy's grants, as the inventory holds them (none), then what the user allowed.
      await options.refreshGrants?.().catch(() => undefined);
      let notGranted: MarketplaceError | null = null;
      if (allow.length)
        await options.registry.grant(id, allow).catch((error: unknown) => {
          notGranted = new MarketplaceError(
            "InstallFailed",
            `${name} was installed, but what you allowed it was not saved; allow it from its page.`,
            String((error as Error)?.message ?? error),
          );
        });
      end(id, notGranted);
      return added;
    } catch (error) {
      const failure = marketplaceErrorOf(error, "InstallFailed", name);
      // A cancelled install is not a failure to show.
      end(id, failure.code === "Cancelled" ? null : failure);
      throw failure;
    }
  }

  return {
    getSnapshot: () => snapshot,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    removable,
    /** Installs the newest compatible version (or `version`). */
    install,
    /** Installs the newest compatible version over the installed one. */
    update: (id: string) => install(id),
    async uninstall(id: string, removeData: boolean) {
      const entry = options.registry.get(id);
      if (!entry) throw new MarketplaceError("UninstallFailed", `${id} is not installed.`);
      const name = entry.manifest.displayName;
      if (!removable(entry))
        throw new MarketplaceError(
          "UninstallFailed",
          `${name} is not installed in Yavin's extensions folder, so it cannot be uninstalled here.`,
        );
      begin(id, { kind: "uninstall", phase: "removing", version: entry.manifest.version });
      try {
        // FEXT-3.2: the running instance is retired before its files go, not after. Removing
        // them under a live extension left its webviews serving from a folder that was no
        // longer there, its providers answering, and an activation event arriving mid-removal
        // able to ask the host to load a file already deleted.
        options.registry.setUninstalling(id, true);
        try {
          await options.reconcile?.();
        } catch (error) {
          options.registry.setUninstalling(id, false);
          throw marketplaceErrorOf(error, "UninstallFailed", name);
        }
        try {
          await io.uninstall(id);
        } catch (error) {
          // The files are still there and the entry is untouched: put the marker back and say
          // so. Not `rediscover()`, which would re-read every extension to learn nothing.
          options.registry.setUninstalling(id, false);
          throw marketplaceErrorOf(error, "UninstallFailed", name);
        }
        // Its disabled state goes with it: a reinstall starts enabled (EXT-02).
        options.registry.remove(id, { forget: true });
        const removed = removeData ? await options.storage.removeAll(id) : 0;
        options.service.settled(id);
        end(id, null);
        return { removedRecords: removed };
      } catch (error) {
        const failure = marketplaceErrorOf(error, "UninstallFailed", name);
        end(id, failure);
        throw failure;
      }
    },
    /** Forgets a shown failure. */
    dismiss(id: string) {
      const { [id]: _gone, ...failures } = snapshot.failures;
      void _gone;
      publish({ failures });
    },
  };
}

export type ExtensionInstaller = ReturnType<typeof createExtensionInstaller>;
