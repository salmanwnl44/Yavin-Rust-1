/**
 * The extension host manager (IDE-08): one per workspace (`WorkspaceServices.extensions`),
 * owning which host generation is current for it. It is not a global object: the workspace
 * owns it, and disposing the workspace disposes it.
 *
 * - **Lazily started.** No process runs until an extension needs to activate.
 * - **Generations.** Every host it makes has a new generation (workspace generation × 1000 + n):
 *   a message from a host it replaced is rejected by identity, never applied.
 * - **Crashes.** A crashed host is finished; the next activation makes a new one. More than
 *   `CRASH_LIMIT` crashes within `CRASH_WINDOW_MS` stop that: extensions stay off until Restart.
 * - **Restart / Reload.** Restart ends the host and starts lazily again -- at once only if a view
 *   of an extension is on screen, to fill it; Reload also re-discovers the installed extensions
 *   first. Neither duplicates anything: contributions are the registry's
 *   (by id) and the old host's run-time contributions are removed with it.
 * - **Trust.** Revoking trust ends the host at once (no extension code keeps running in a folder
 *   no longer trusted); trusting it again lets extensions activate on their next event.
 */
import type { ActivationEvent } from "./manifest.ts";
import { ExtensionError } from "./errors.ts";
import {
  createExtensionHost,
  type ExtensionHost,
  type ExtensionHostOptions,
  type HostSnapshot,
} from "./host.ts";
import type { RegisteredExtension } from "./registry.ts";
import type { DocumentInfo } from "./window.ts";

/** What a caller is told when limited mode has nothing it may run (FEXT-4.3). */
const NOT_TRUSTED =
  "This folder is not trusted, so its extensions' code does not run. Trust it from File › Manage Workspace Trust.";
const TRUST_REVOKED =
  "This folder is no longer trusted: its extensions were stopped. Trust it again to run them.";

export const CRASH_LIMIT = 3;
export const CRASH_WINDOW_MS = 60_000;
/**
 * How long after the nth crash within the window the host is made again (FEXT-4.2). The last
 * entry stands for any crash beyond the list, so the table outliving a change to `CRASH_LIMIT`
 * does not leave a crash with no wait.
 */
export const CRASH_BACKOFF_MS: readonly number[] = [1_000, 5_000, 20_000];

export interface ManagerSnapshot extends HostSnapshot {
  /** Restarts made by crashes within the window; at the limit the host is not restarted. */
  crashes: number;
  /** Why extensions are held off (trust revoked, crashed repeatedly), if they are. */
  held: string | null;
  /**
   * What holds them off, decided where the hold is made -- never read back from `held`, whose
   * text can include an extension's own output (a crash's last line).
   */
  heldBy: HoldKind | null;
  /**
   * Limited mode (FEXT-4.3): the folder is not trusted, so only extensions whose manifest
   * declares `capabilities.untrustedWorkspaces` run. Extensions are **not** held off -- a host
   * is made as usual and those extensions activate in it -- which is why this is a field of its
   * own and not `heldBy: "trust"`. The two clear differently, and `held` saying "extensions are
   * off" while code was running would be a lie the view has no way to see through.
   */
  limited: boolean;
  /**
   * The lifecycle operation running now, if one is (FEXT-2.1). The Extensions view disables its
   * controls while there is one, rather than letting a second Reload be asked for.
   */
  busy: LifecycleKind | null;
  /**
   * What the window should say about the host having crashed (FEXT-4.2): that it is coming back,
   * or that it is not. A field of the snapshot rather than a notification raised at the moment
   * of the crash, so a window that re-renders still shows it and there is one answer to "are
   * extensions running".
   */
  notice: HostNotice | null;
}

/** What the window says about a host that crashed (FEXT-4.2). */
export interface HostNotice {
  /** `restarting`: a new host is coming. `crashed`: it crashed too often to keep trying. */
  kind: "restarting" | "crashed";
  /** The host's last words, as it went. */
  reason: string;
  /** Crashes counted inside the window. */
  crashes: number;
  /** Whether offering Restart is worth anything. */
  restartable: boolean;
}

/** What one lifecycle operation is: the queue runs them one at a time, in the order asked. */
export type LifecycleKind = "restart" | "reload" | "trust" | "dispose" | "inventory";

/** Workspace Trust (cleared by trusting the folder), or crashes (cleared by Restart/Reload). */
export type HoldKind = "trust" | "crashes";

export type ManagerOptions = Omit<ExtensionHostOptions, "generation" | "onCrash"> & {
  /** The workspace context's generation: host generations are derived from it. */
  workspaceGeneration: number;
  /** Re-discovers installed extensions (Reload). */
  rediscover?(): Promise<unknown>;
  /**
   * Re-reads each registered extension's grants, signature and integrity from the inventory
   * (FEXT-3.3). Wanted after another window has written it: a grant revoked there is a decision
   * this window must show, and the install path already refreshes them for its own writes.
   */
  refreshGrants?(): Promise<unknown>;
  now?(): number;
  /**
   * How long after a crash the host is made again (FEXT-4.2), by crash. Given by the tests,
   * which have a real host and a real transport to drive and so cannot mock `setTimeout` out
   * from under them.
   */
  crashBackoffMs?: readonly number[];
};

export function createExtensionHostManager(options: ManagerOptions) {
  const now = options.now ?? (() => Date.now());
  const listeners = new Set<() => void>();
  let count = 0;
  /**
   * The host and the subscription to it, together (FEXT-2.1).
   *
   * Two fields let `end()` await one host's `dispose()` and then call whatever `stopHost` held
   * by the time the await returned -- which, if a host had been made meanwhile, was the new
   * host's subscription. Ending one host unsubscribed from another.
   */
  let live_: { host: ExtensionHost; stop: () => void } | null = null;
  /** The host this manager holds now, if it holds one. */
  const running = (): ExtensionHost | null => live_?.host ?? null;
  let crashes: number[] = [];
  /** What the window says about a crash, until a new host is up or the user clears it. */
  let notice: HostNotice | null = null;
  /** The wait before the host is made again after a crash (FEXT-4.2). */
  let comingBack: ReturnType<typeof setTimeout> | null = null;
  const backoff = options.crashBackoffMs ?? CRASH_BACKOFF_MS;
  let held: string | null = null;
  let heldBy: HoldKind | null = null;
  /** Limited mode (FEXT-4.3): cleared only by the folder being trusted. */
  let limited = false;
  /** What to say when limited mode leaves nothing to run: revoked reads differently. */
  let limitedReason = NOT_TRUSTED;
  /** Whether this entry's code may run here: always when trusted, else only if it declares. */
  const mayRun = (entry: RegisteredExtension) => !limited || entry.manifest.untrustedWorkspaces;
  /** Whether anything at all may run here: false in limited mode with nothing that declares. */
  const anythingMayRun = () =>
    !limited ||
    options.registry
      .getSnapshot()
      .extensions.some(
        (entry) => entry.enabled && !entry.pending && entry.manifest.main && mayRun(entry),
      );
  const hold = (kind: HoldKind | null, why: string | null) => {
    heldBy = kind;
    held = kind ? why : null;
  };
  let disposed = false;
  /**
   * One queue for every operation that replaces the host (FEXT-2.1).
   *
   * They all change the same single host slot, so they cannot run together: a Reload during a
   * Restart ended the host the Restart had just made, and the second of two Reloads re-discovered
   * the extensions while the first was still registering them. One queue rather than a lock each,
   * because finer grain buys nothing here and costs the ability to reason about it.
   */
  let chain: Promise<void> = Promise.resolve();
  let inFlight: LifecycleKind | null = null;
  /** Kinds asked for and not started yet, in order: what `busy` reports before one begins. */
  const waiting: LifecycleKind[] = [];
  /**
   * What the window last asked the folder's trust to be.
   *
   * Read by the queued trust operation instead of the value its own caller passed, because two
   * requests of the same kind are coalesced into one run: without this, a grant queued just
   * before a revocation would run as a grant and the revocation would be dropped -- extensions
   * left running in a folder the person had just stopped trusting. The last word wins, and the
   * hold itself is applied before any of this (see `setTrusted`).
   */
  let trustWanted: boolean | null = null;
  /** A request of a kind already waiting its turn: the same promise, not a second operation. */
  const queued = new Map<LifecycleKind, Promise<void>>();
  /**
   * What the window is told is going on. The kind running, or -- before the queue has had its
   * turn, which is a microtask away -- the first one asked for. A view that disables its
   * controls needs that from the moment the person clicks, not a tick later (FEXT-2.4).
   */
  const busy = (): LifecycleKind | null => inFlight ?? waiting[0] ?? null;

  const serialize = (kind: LifecycleKind, run: () => Promise<void>): Promise<void> => {
    const already = queued.get(kind);
    // Asking twice for the same thing is asking once. The one already waiting has not started,
    // so it will do what this caller wants when it does.
    if (already) return already;
    waiting.push(kind);
    publish();
    const mine = chain.then(async () => {
      queued.delete(kind);
      const at = waiting.indexOf(kind);
      if (at >= 0) waiting.splice(at, 1);
      inFlight = kind;
      publish();
      try {
        await run();
      } finally {
        inFlight = null;
        publish();
      }
    });
    queued.set(kind, mine);
    // The chain goes on whatever happened, or one failure would stop every operation after it.
    chain = mine.then(
      () => undefined,
      () => undefined,
    );
    return mine;
  };

  /**
   * The live host, once nothing is replacing it (FEXT-2.1).
   *
   * What the asynchronous entry points use. `current()` stays synchronous for the internals that
   * run *inside* the queue -- `resume` among them -- which would deadlock waiting on it.
   */
  const live = async (asking?: string): Promise<ExtensionHost> => {
    await chain;
    return current(asking);
  };
  let lastHost: HostSnapshot | null = null;
  const events: ActivationEvent[] = [];
  /** Extensions' views on screen: a new host fills them. */
  const shown = new Set<string>();

  const empty = (): HostSnapshot => ({
    workspace: options.workspace,
    generation: options.workspaceGeneration * 1000 + count,
    host: "idle",
    hostReason: null,
    statuses: {},
    views: {},
    denied: {},
    unsupported: {},
  });
  let snapshot: ManagerSnapshot = {
    ...empty(),
    crashes: 0,
    held: null,
    heldBy: null,
    limited: false,
    busy: null,
    notice: null,
  };
  const publish = () => {
    const base = running()?.getSnapshot() ?? lastHost ?? empty();
    // "It is coming back" has served its purpose once it is back.
    if (notice?.kind === "restarting" && base.host === "running") notice = null;
    snapshot = {
      ...base,
      crashes: crashes.length,
      held,
      heldBy,
      limited,
      busy: busy(),
      notice,
    };
    for (const listener of [...listeners]) {
      try {
        listener();
      } catch {
        /* One listener's failure is not the others'. */
      }
    }
  };

  /** The live host, made when first needed (and after a crash). */
  const current = (asking?: string): ExtensionHost => {
    if (disposed) throw new ExtensionError("HostDisposed", null, "The workspace was closed.");
    if (held)
      throw new ExtensionError(
        heldBy === "trust" ? "TrustRequired" : "HostCrashedRepeatedly",
        null,
        held,
      );
    // FEXT-4.3: limited mode makes a host as usual -- but not for nothing. With no enabled
    // extension declaring `untrustedWorkspaces` there is nothing it could load, so a process is
    // not started and the caller is refused, exactly as an untrusted folder used to refuse.
    if (!anythingMayRun()) throw new ExtensionError("TrustRequired", null, limitedReason);
    const already = running();
    if (already && !already.finished) return already;
    count++;
    const made = createExtensionHost({
      ...options,
      generation: options.workspaceGeneration * 1000 + count,
      onCrash: (reason) => {
        const at = now();
        crashes = [...crashes.filter((when) => at - when < CRASH_WINDOW_MS), at];
        const over = crashes.length >= CRASH_LIMIT;
        // A trust hold is not replaced by a crash hold: only trusting the folder ends it.
        if (over && heldBy !== "trust")
          hold(
            "crashes",
            `The extension host crashed ${crashes.length} times in a minute (last: ${reason}). Restart it from the Extensions view.`,
          );
        // FEXT-4.2: until it has crashed too often, the host comes back by itself -- a crash
        // used to leave the window with no extensions and nothing said, until the person found
        // the crash reason in the runtime diagnostics and pressed Restart.
        notice = {
          kind: over ? "crashed" : "restarting",
          reason,
          crashes: crashes.length,
          restartable: true,
        };
        lastHost = made.getSnapshot();
        publish();
        // Only `over` here: a hold set between now and the wait ending is caught when it ends,
        // which is also where a hold set by anything else (trust) is caught.
        if (!over) comeBack(reason, crashes.length - 1);
      },
    });
    live_?.stop();
    live_ = { host: made, stop: made.subscribe(publish) };
    publish();
    // The window's one-shot events reach a new host too, so its extensions can activate on them.
    for (const event of events) void made.fire(event);
    for (const view of shown) if (view !== asking) void made.showView(view).catch(() => undefined);
    return made;
  };

  /**
   * Makes the host again after a crash, once the wait for this crash is over (FEXT-4.2).
   *
   * Through the lifecycle queue, not straight into `current()`: a user-initiated Reload or
   * Restart must not find the host replaced under it, and the operations that replace the host
   * are exactly what that queue is for (FEXT-2.1).
   */
  const comeBack = (reason: string, crash: number) => {
    if (comingBack) clearTimeout(comingBack);
    comingBack = setTimeout(
      () => {
        comingBack = null;
        // Belt to the `over` brace: a hold or a close that happened during the wait. Defensive
        // rather than load-bearing -- a queued restart under a hold fails harmlessly -- but a
        // failed operation in the log is worse than one not attempted.
        if (disposed || held) return;
        void serialize("restart", async () => {
          await end(`Restarted after a crash: ${reason}`);
          resume();
        }).catch(() => undefined);
      },
      backoff[Math.min(crash, backoff.length - 1)] ?? 0,
    );
    // A window waiting for its host to come back is not a window holding itself open.
    comingBack.unref?.();
  };

  /** An event reaches a host only if an extension waits for it, or one is already running. */
  /**
   * `queue`: whether to take the lifecycle queue's turn first (FEXT-2.1).
   *
   * False for the replay `resume` does, which runs *inside* the queue: waiting there would be
   * waiting on the operation that is running, which is this one.
   */
  const fireEvent = async (event: ActivationEvent, queue = true): Promise<void> => {
    if (disposed || held) return;
    const waiting = options.registry.getSnapshot().extensions.some(
      (entry) =>
        entry.enabled &&
        // FEXT-3.1: shown as enabled is not the same as accepted -- nothing is loaded for an
        // extension whose enabled state the native inventory has not taken yet.
        !entry.pending &&
        entry.manifest.main &&
        // FEXT-4.3: in limited mode an event nothing may act on is not worth a host.
        mayRun(entry) &&
        entry.manifest.activationEvents.some((wanted) => wanted.kind === event.kind),
    );
    if (!waiting && !running()) return;
    await (queue ? await live() : current()).fire(event);
  };
  /**
   * EXT-27: an extension installed or enabled after the window's one-shot events (startup, the
   * folder opening) still activates on them, as in VS Code -- not only at the next window. Once
   * per registry entry (a new version is a new entry; disabling forgets it), never while held.
   */
  const started = new WeakSet<RegisteredExtension>();
  const waitsForFired = (entry: RegisteredExtension) =>
    entry.manifest.activationEvents.some((wanted) => events.some((e) => e.kind === wanted.kind));
  /** What the one-shot events already reach (those fired now, or a new host's replay). */
  const markStarted = () => {
    for (const entry of options.registry.getSnapshot().extensions)
      if (entry.enabled && !entry.pending) started.add(entry);
  };
  const startLate = () => {
    if (disposed || held || !events.length) return;
    for (const entry of options.registry.getSnapshot().extensions) {
      if (!entry.enabled) {
        started.delete(entry);
        continue;
      }
      // FEXT-3.1: enabled here, not yet accepted natively -- neither started nor forgotten. The
      // registry publishes again when the write settles, and this runs then.
      if (entry.pending) continue;
      if (started.has(entry)) continue;
      started.add(entry);
      if (!entry.manifest.main || !waitsForFired(entry)) continue;
      // FEXT-4.3: in limited mode only an extension that declares it activates. Marked started
      // all the same -- trusting the folder resumes, which starts it then.
      if (!mayRun(entry)) continue;
      void (async () => {
        // The queue's turn, because this runs from a registry change and not from inside an
        // operation: an extension installed during a Reload activates in the host that Reload
        // makes, not in the one it is about to end.
        const host = await live();
        await host.reconcile(); // a replaced version is retired first
        await host.activate(entry.id);
      })().catch(() => undefined);
    }
  };
  const stopFollowing = options.registry.subscribe(startLate);

  /** After a restart, a reload or trust granted: views on screen are filled; events, lazily. */
  const resume = () => {
    if (disposed || held) return;
    markStarted();
    if (shown.size) current();
    for (const event of events) void fireEvent(event, false).catch(() => undefined);
  };

  const end = async (reason: string) => {
    // Taken into a local before anything is awaited: what is stopped afterwards is this host's
    // own subscription, not whatever the field holds by then (FEXT-2.1).
    const ending = live_;
    live_ = null;
    if (ending) {
      await ending.host.dispose();
      lastHost = { ...ending.host.getSnapshot(), hostReason: reason };
      ending.stop();
    }
    publish();
  };

  return {
    getSnapshot: () => snapshot,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    // Async throughout: a held or closed manager rejects; it never throws at the caller.
    activate: async (id: string) => (await live()).activate(id),
    /** Tries an extension that failed to activate once more, now (FEXT-4.1). */
    retryActivation: async (id: string) => (await live()).retryActivation(id),
    /** The window put the crash notice away (FEXT-4.2); the hold, if any, stays. */
    dismissNotice() {
      if (!notice) return;
      notice = null;
      publish();
    },
    /** Makes the live host agree with the registry now (EXT-05); nothing to do without one. */
    reconcile: async () => {
      const one = running();
      if (one && !one.finished) await one.reconcile();
    },
    /**
     * An activation event. Startup and the workspace opening are remembered: a host made later
     * (after a crash, a restart, a reload) hears them too.
     */
    async fire(event: ActivationEvent): Promise<void> {
      if (
        (event.kind === "startup" || event.kind === "workspace") &&
        !events.some((e) => e.kind === event.kind)
      )
        events.push(event);
      if (!held) markStarted();
      await fireEvent(event);
    },
    executeCommand: async (command: string, ...args: unknown[]) =>
      (await live()).executeCommand(command, ...args),
    /** A status bar item was clicked (EXT-25): only a running host has any. */
    activateStatusItem: async (id: string) =>
      running() && !running()!.finished ? running()!.activateStatusItem(id) : undefined,
    /**
     * Before a save (EXT-29): the edits of the extensions following will-save, within their
     * budget; none without a running host (no extension can be following then).
     */
    willSave: async (document: DocumentInfo, reason: "manual" | "afterDelay" | "focusOut") =>
      running() && !running()!.finished && !held ? running()!.willSave(document, reason) : [],
    showView: async (view: string) => {
      // Remembered even while held: trust granted or a restart fills it. Added before the
      // queue is waited on, so a host made meanwhile fills this view as it starts.
      shown.add(view);
      return (await live(view)).showView(view);
    },
    hideView: (view: string) => {
      shown.delete(view);
      running()?.hideView(view);
    },
    /** Ends the host; extensions activate again, lazily, in a new one. Clears a crash hold. */
    restart(): Promise<void> {
      return serialize("restart", async () => {
        crashes = [];
        notice = null;
        if (comingBack) clearTimeout(comingBack);
        comingBack = null;
        if (heldBy === "crashes") hold(null, null);
        await end("Restarted.");
        resume();
      });
    },
    /**
     * Takes on an inventory another window wrote (FEXT-3.3): the installed set and the grants,
     * and **not** the host.
     *
     * Deliberately not `reload()`. Reloading ends the host, so every extension running in this
     * window would lose its state because a different window installed something -- which is
     * the thing #447's delta rediscovery exists to avoid. The delta leaves an unchanged copy
     * registered and running and touches only what moved.
     *
     * On the queue all the same, so it cannot interleave with a reload or a trust change that
     * is replacing the host underneath it.
     *
     * No generation is compared here. The native side only emits when the count beside the
     * document has moved past what this window last took on (`written_elsewhere`), so an event
     * already means another window's write; tracking it again in the renderer would be a second,
     * worse copy of that.
     */
    refreshInventory(): Promise<void> {
      return serialize("inventory", async () => {
        await options.rediscover?.();
        await options.refreshGrants?.();
        publish();
      });
    },
    /** Ends the host, re-discovers the installed extensions, and starts lazily again. */
    reload(): Promise<void> {
      return serialize("reload", async () => {
        await end("Reloaded.");
        await options.rediscover?.();
        crashes = [];
        if (heldBy === "crashes") hold(null, null);
        publish();
        resume();
      });
    },
    /**
     * Workspace Trust changed. Revoked: the host ends now, and the window enters limited mode.
     * Granted: limited mode ends and extensions may activate.
     *
     * `limited` goes on **before** the queue, and the queued part reads the latest request
     * rather than this call's own. Trust is a boundary, so it fails closed on the instant: from
     * the moment the folder stops being trusted, every extension that does not declare
     * `untrustedWorkspaces` is refused, so nothing of theirs starts while the host they were in
     * is being ended. Waiting its turn to do that would have left extensions allowed to act in
     * a folder that was no longer trusted.
     *
     * The host itself is ended rather than kept (FEXT-4.3): code that was running in a folder
     * the user has just stopped vouching for must stop, including the code of an extension that
     * declares it -- it was loaded under a trust that has been withdrawn. What declares the
     * capability activates again in the next host, lazily.
     */
    setTrusted(trusted: boolean): Promise<void> {
      trustWanted = trusted;
      if (!trusted) {
        limitedReason =
          running() && !running()!.finished ? TRUST_REVOKED : limited ? limitedReason : NOT_TRUSTED;
        limited = true;
      }
      publish();
      return serialize("trust", async () => {
        // The latest word, not the one this run was queued with: a later revocation must win
        // over a grant it was coalesced with, never the other way round.
        const wanted = trustWanted ?? trusted;
        trustWanted = null;
        if (!wanted) {
          limited = true;
          // A trust hold from an older Yavin's state, or a crash hold, is left exactly as it
          // was: limited mode is not a way out of either.
          await end("Trust was revoked.");
          return;
        }
        if (!limited && heldBy !== "trust") return;
        limited = false;
        if (heldBy === "trust") hold(null, null);
        publish();
        resume();
      });
    },
    dispose(): Promise<void> {
      return serialize("dispose", async () => {
        if (disposed) return;
        disposed = true;
        if (comingBack) clearTimeout(comingBack);
        comingBack = null;
        notice = null;
        stopFollowing();
        await end("The workspace was closed.");
        listeners.clear();
      });
    },
  };
}

export type ExtensionHostManager = ReturnType<typeof createExtensionHostManager>;
