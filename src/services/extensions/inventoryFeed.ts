/**
 * What this window does when another window changes the installed extensions (FEXT-3.3).
 *
 * Every Yavin window is its own process, so an install, an uninstall, a disable or a revoked
 * grant made in one window is invisible in the others until something there happens to read the
 * inventory. A window sitting with the Extensions view open showed what was true when it last
 * had reason to ask, which for a list of what is installed is the wrong answer often enough to
 * be worth fixing.
 *
 * The native side already decides *when*: `store_events.rs` polls the count beside the inventory
 * document and emits `ext-inventory-changed` only when it has moved past what this window last
 * took on (`extension_service.rs`'s `written_elsewhere`). So an event here already means another
 * window's write, and the window's own writes do not produce one.
 *
 * **No generation is tracked in this module, deliberately.** FEXT-3.3 was written expecting the
 * event to carry one, so the window could ignore events at or below the last it applied. The
 * event carries `{ store }` and nothing else -- and it does not need to carry more, because the
 * filtering it was for is what `written_elsewhere` already does, against the actual counter
 * rather than against a number the renderer would have to keep in step. A second copy of that
 * accounting in the renderer could only be a worse one.
 *
 * What it does *not* do is reload: the host stays up and the extensions running in it keep their
 * state. `manager.refreshInventory()` takes the delta and the grants and leaves the host alone.
 *
 * A module of its own rather than more code in `workspaces.ts`, so it can be tested without a
 * window: `listen` is a parameter.
 */
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";

/** The event the native side sends when another window has written the inventory. */
export const INVENTORY_CHANGED = "ext-inventory-changed";

/** What the event carries: which store moved, and nothing else (`store_events.rs`'s `Changed`). */
export interface InventoryChanged {
  readonly store: string;
}

/** Just enough of Tauri's `listen` to be given a fake one. */
export type Listen = <T>(
  event: string,
  handler: (event: { payload: T }) => void,
) => Promise<() => void>;

export interface InventoryFeedOptions {
  /** Takes on the delta and the grants, through the manager's lifecycle queue. */
  refreshInventory(): Promise<unknown>;
  /**
   * Re-reads the profiles, if anything in this window is showing them.
   *
   * Separate from `refreshInventory` because the profiles live in the same inventory document
   * but are not the manager's to hold: the Settings page keeps them, and a profile created or
   * deleted in another window is a change to a list it is showing.
   */
  refreshProfiles?(): Promise<unknown>;
  /** How to listen; the window's own by default. */
  listen?: Listen;
  /** Where a failure is reported. Nothing here is worth interrupting the window for. */
  report?: (problem: string) => void;
}

/**
 * Starts listening. Returns a function that stops.
 *
 * Both refreshes are attempted on every event, and a failure in one does not stop the other: they
 * read different things and either can fail on its own (the inventory being written at that very
 * moment, most likely, which the next event or the next read settles).
 *
 * Overlapping events are not a problem to solve here. `refreshInventory` goes through the
 * manager's queue, which coalesces a second request for the same kind into the one already
 * waiting -- so a burst of events from another window installing several extensions costs one
 * pass, not one per event.
 */
export function attachInventoryFeed(options: InventoryFeedOptions): () => void {
  const report =
    options.report ?? ((problem: string) => console.warn(`Inventory feed: ${problem}`));
  const listen: Listen =
    options.listen ??
    (<T>(event: string, handler: (event: { payload: T }) => void) =>
      getCurrentWebviewWindow().listen<T>(event, handler));

  let stopped = false;
  const unsubscribe = listen<InventoryChanged>(INVENTORY_CHANGED, () => {
    // Not awaited: an event handler that waits blocks nothing useful, and the queue is what
    // orders these against each other.
    void Promise.allSettled([
      options.refreshInventory(),
      options.refreshProfiles?.() ?? Promise.resolve(),
    ]).then((settled) => {
      for (const one of settled)
        if (one.status === "rejected")
          report(`taking on another window's change failed: ${String(one.reason)}`);
    });
  }).catch((failure: unknown) => {
    report(`could not listen for ${INVENTORY_CHANGED}: ${String(failure)}`);
    return () => {};
  });

  return () => {
    if (stopped) return;
    stopped = true;
    // The subscription may still be being set up; stopping waits for it rather than leaking it.
    void unsubscribe.then((stop) => stop());
  };
}
