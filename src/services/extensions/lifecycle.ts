/**
 * What the window shows while the manager is running a lifecycle operation (FEXT-2.4).
 *
 * One of them runs at a time -- the manager queues restart, reload, trust and dispose, because
 * each replaces the host (`manager.ts`) -- and every control that asks for one is held while it
 * does. The reason is decided from the manager's own snapshot rather than from state a view
 * keeps, so a control is held by an operation started anywhere: the Extensions menu, the runtime
 * diagnostics, a profile switch, safe mode, the inventory notice, an extension's Settings page,
 * or the window itself.
 */
import type { LifecycleKind } from "./manager.ts";

export const LIFECYCLE_RUNNING: Record<LifecycleKind, string> = {
  restart: "The extension host is restarting.",
  reload: "Extensions are reloading.",
  trust: "Workspace trust is being applied to the extensions.",
  dispose: "Extensions are stopping.",
};

/** Why a lifecycle control is held, or nothing while no operation is running. */
export const lifecycleReason = (busy: LifecycleKind | null): string | undefined =>
  busy ? LIFECYCLE_RUNNING[busy] : undefined;
