/**
 * Whether Yavin's registry index was authenticated (EXT-20), as the Extensions view says it.
 * The native side decides it (`registry_trust.rs`: the index's signature under a key Yavin pins
 * for that very registry, its freshness, no replay) each time it fetches the index -- and again,
 * on its own, before any install: what is shown here only informs. A signed index proves the
 * listed packages are the ones the registry's key holder published; it says nothing about who
 * wrote an extension.
 */
export interface IndexVerification {
  status:
    | "verified"
    | "unanchored"
    | "missing"
    | "signatureUnavailable"
    | "invalid"
    | "unknownKey"
    | "keyRevoked"
    | "keyExpired"
    | "wrongRegistry"
    | "expired"
    | "replay"
    | "malformed"
    | "unavailable"
    | "stateInvalid";
  registryId: string | null;
  keyId: string | null;
  sequence: number | null;
  issuedAt: string | null;
  expiresAt: string | null;
  sha256: string;
  anchorsRevision: number;
  /**
   * Why the acceptance was not written down, when it could not be (EXT-10.3).
   *
   * The index is still verified: a record that cannot be *written* does not make a correctly
   * signed index untrustworthy, it only means this device will not remember accepting it past
   * this run. A record that cannot be *read* is a different thing and still shows as
   * `stateInvalid`.
   */
  recordWarning: string | null;
}

/** What the window knows of a registry's index: authenticated (or not), or unreachable. */
export type RegistryTrust =
  { kind: "checked"; verification: IndexVerification } | { kind: "unreachable"; error: string };

/**
 * A trust state read back from where it was kept (the cached index's entry, EXT-22), strictly:
 * anything that is not one is no state at all, and the index is fetched and checked again. A
 * status this Yavin does not know is kept as it is -- it is described as "not checked", which
 * refuses, rather than taken for a verified index.
 */
export function asRegistryTrust(value: unknown): RegistryTrust | null {
  if (!value || typeof value !== "object") return null;
  const raw = value as Record<string, unknown>;
  if (raw.kind === "unreachable")
    return typeof raw.error === "string" ? { kind: "unreachable", error: raw.error } : null;
  if (raw.kind !== "checked" || !raw.verification || typeof raw.verification !== "object")
    return null;
  const v = raw.verification as Record<string, unknown>;
  if (typeof v.status !== "string" || typeof v.sha256 !== "string") return null;
  const line = (one: unknown) => (typeof one === "string" ? one : null);
  const count = (one: unknown) => (typeof one === "number" ? one : null);
  return {
    kind: "checked",
    verification: {
      status: v.status as IndexVerification["status"],
      registryId: line(v.registryId),
      keyId: line(v.keyId),
      sequence: count(v.sequence),
      issuedAt: line(v.issuedAt),
      expiresAt: line(v.expiresAt),
      sha256: v.sha256,
      anchorsRevision: count(v.anchorsRevision) ?? 0,
      recordWarning: line(v.recordWarning),
    },
  };
}

export interface RegistryTrustDescription {
  tone: "good" | "warning" | "error";
  title: string;
  detail: string;
  /** Whether extensions with code can be installed from it. */
  installsCode: boolean;
}

export function describeRegistryTrust(
  trust: RegistryTrust | null,
): RegistryTrustDescription | null {
  if (!trust) return null;
  if (trust.kind === "unreachable")
    return {
      tone: "warning",
      title: "Registry unavailable",
      detail:
        "Yavin could not reach the registry, so its index could not be checked. What is shown may be a copy kept from before; nothing is installed until the registry answers and its index verifies. Check your connection and refresh.",
      installsCode: false,
    };
  const v = trust.verification;
  const key = v.keyId ? ` (key ${v.keyId})` : "";
  const refused = (title: string, why: string, next: string): RegistryTrustDescription => ({
    tone: "error",
    title,
    detail: `${why} Nothing is installed or updated from it. ${next}`,
    installsCode: false,
  });
  switch (v.status) {
    case "verified":
      return {
        tone: "good",
        title: "Registry index verified",
        detail: `The list of extensions and their checksums is signed with the key this Yavin pins for this registry${key}${v.issuedAt ? `, published ${v.issuedAt}` : ""}${v.expiresAt ? ` (valid until ${v.expiresAt})` : ""}. That proves the packages are the ones the registry published -- not who wrote them.`,
        installsCode: true,
      };
    case "unanchored":
      return {
        tone: "warning",
        title: "Registry not verified",
        detail:
          "This registry has no key that Yavin trusts, so its index cannot be authenticated. Themes and snippets can be installed from it; extensions with code cannot.",
        installsCode: false,
      };
    case "missing":
      return refused(
        "Registry index not signed",
        "This registry's index has no signature.",
        "Try again later; if it persists, the registry may have been tampered with.",
      );
    case "signatureUnavailable":
      return refused(
        "Registry could not be reached",
        "This registry's signature could not be fetched, so its index could not be authenticated.",
        "This is a problem reaching the registry, not a problem with the index: try again.",
      );
    case "invalid":
      return refused(
        "Registry index altered",
        "This registry's index does not match its signature: it was changed after it was signed.",
        "Do not install from it; try again later.",
      );
    case "unknownKey":
      return refused(
        "Registry key not trusted",
        `This registry's index is signed with a key this Yavin does not trust${key}.`,
        "If the registry changed its key, update Yavin to get the new one.",
      );
    case "keyRevoked":
      return refused(
        "Registry key revoked",
        `This registry's index is signed with a key Yavin no longer trusts (revoked)${key}.`,
        "Update Yavin; do not install from it meanwhile.",
      );
    case "keyExpired":
      return refused(
        "Registry key expired",
        `This registry's index is signed with a key whose trust has ended${key}.`,
        "Update Yavin to get its current key.",
      );
    case "wrongRegistry":
      return refused(
        "Wrong registry",
        "The index served here is signed for another registry.",
        "Check the registry address in Settings.",
      );
    case "expired":
      return refused(
        "Registry index expired",
        `This registry's index is past its expiry date${v.expiresAt ? ` (${v.expiresAt})` : ""}.`,
        "Try again later, when it has been published again.",
      );
    case "replay":
      return refused(
        "Older registry index",
        "This registry served an older index than this Yavin accepts -- older than one it already accepted, or than the minimum its release requires: a downgrade.",
        "Try again later; if it persists, the registry or your connection may be tampered with.",
      );
    case "stateInvalid":
      return refused(
        "Registry replay record unreadable",
        "Yavin's record of the registry indexes it accepted cannot be read, so an older index could not be told from a current one. The record was left as it is.",
        "Reset it to continue: replay protection then starts again from this index.",
      );
    case "malformed":
      return refused(
        "Registry index unreadable",
        "This registry's index or its signature cannot be read unambiguously.",
        "Try again later.",
      );
    default:
      return refused(
        "Registry not checked",
        "Yavin could not check this registry's index (its trust anchors cannot be read).",
        "Reinstall or update Yavin.",
      );
  }
}

/**
 * Why installing or updating from the registry the view shows would be refused now (EXT-22),
 * from the native verification of its index: its title, or null when it would not be. A
 * failed index refuses everything; one with no trusted key (or not reachable) refuses code.
 * The native side refuses on its own -- this only keeps the view from offering what it would
 * refuse, so an index that failed never reads as an update available.
 */
export function registryRefusal(trust: RegistryTrust | null, hasCode: boolean): string | null {
  const said = describeRegistryTrust(trust);
  if (!said || said.installsCode) return null;
  if (said.tone === "error" || trust?.kind === "unreachable" || hasCode) return said.title;
  return null;
}

/** The last trust state of each registry (by URL) the window loaded an index from. */
export function createRegistryTrustStore() {
  const states = new Map<string, RegistryTrust>();
  let last: RegistryTrust | null = null;
  const listeners = new Set<() => void>();
  let version = 0;
  return {
    set(registryUrl: string, trust: RegistryTrust) {
      states.set(registryUrl, trust);
      last = trust;
      version++;
      for (const listener of [...listeners]) listener();
    },
    get: (registryUrl: string) => states.get(registryUrl) ?? null,
    /** The registry loaded last (the one the view shows). */
    latest: () => last,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    getSnapshot: () => version,
  };
}

export const registryTrust = createRegistryTrustStore();
