/**
 * What the window shows while the manager is running a lifecycle operation (FEXT-2.4).
 *
 * One of them runs at a time -- the manager queues restart, reload, trust, dispose and taking on
 * another window's inventory, four of which replace the host (`manager.ts`) -- and every control
 * that asks for one is held while it does. The reason is decided from the manager's own snapshot rather than from state a view
 * keeps, so a control is held by an operation started anywhere: the Extensions menu, the runtime
 * diagnostics, a profile switch, safe mode, the inventory notice, an extension's Settings page,
 * or the window itself.
 */
import { ACTIVATION_ATTEMPTS, type ExtensionState } from "./host.ts";
import type { HostNotice, LifecycleKind } from "./manager.ts";

export const LIFECYCLE_RUNNING: Record<LifecycleKind, string> = {
  restart: "The extension host is restarting.",
  reload: "Extensions are reloading.",
  trust: "Workspace trust is being applied to the extensions.",
  dispose: "Extensions are stopping.",
  inventory: "Extensions installed in another window are being taken on.",
};

/** Why a lifecycle control is held, or nothing while no operation is running. */
export const lifecycleReason = (busy: LifecycleKind | null): string | undefined =>
  busy ? LIFECYCLE_RUNNING[busy] : undefined;

// --- FEXT-4.4: what the window says about a crash, and about a retry ---------------------------

/**
 * What the crash banner says, from the manager's snapshot (FEXT-4.4).
 *
 * The notice is a field of the snapshot rather than a toast raised at the moment of the crash, so
 * a window that re-renders still shows it and there is one answer to "are extensions running".
 * The text is decided here rather than in the view, because this is the part of it that can be
 * tested without a browser (#627).
 *
 * The host's last words are an extension's own output, so they are put at the end as a quotation
 * and never used to decide anything -- a crash reason reading "TrustRequired: …" is still a
 * crash (EXT-06).
 */
export const describeNotice = (notice: HostNotice): { title: string; detail: string } => ({
  title:
    notice.kind === "restarting"
      ? "Extensions stopped unexpectedly and are starting again."
      : "Extensions stopped unexpectedly and are not running.",
  detail:
    notice.kind === "restarting"
      ? `${plural(notice.crashes)} in the last minute. The last one said: ${notice.reason}`
      : `${plural(notice.crashes)} in the last minute, so Yavin stopped trying. The last one said: ${notice.reason}`,
});

const plural = (crashes: number) => (crashes === 1 ? "One crash" : `${crashes} crashes`);

/**
 * What a failed extension's row says about its attempts, and whether a retry is worth offering
 * (FEXT-4.1, shown by FEXT-4.4).
 *
 * `attempts` counts activations that failed. Yavin tries `ACTIVATION_ATTEMPTS` times by itself
 * for a reason that might pass; past that, only the user asking again changes anything -- which
 * is exactly when a Retry button is the whole point rather than a second guess.
 */
export const describeAttempts = (
  status: { state: ExtensionState; attempts?: number } | undefined,
): string | null => {
  const attempts = status?.attempts ?? 0;
  if (!attempts || status?.state === "active") return null;
  if (attempts < ACTIVATION_ATTEMPTS)
    return `Attempt ${attempts} of ${ACTIVATION_ATTEMPTS}; it will try again.`;
  return `It failed ${attempts === 1 ? "once" : `${attempts} times`} and will not try again by itself.`;
};
