/**
 * Where an installed copy came from, as the marketplace reads it (EXT-22): the inventory records
 * it when the copy is installed (`NativeProvenance`), and the window uses it to keep one
 * marketplace from speaking for another's extensions.
 *
 * Two registries can publish an extension with the same id -- and Open VSX certainly publishes
 * ids Yavin's registry also has -- so an id alone says nothing about whether a listing is a
 * newer version of what is installed. An update is offered only by the marketplace the copy came
 * from, and an extension's page says when the versions it lists are another source's.
 */

/** What the inventory recorded about where a copy came from. */
export interface InstalledOrigin {
  kind: "registry" | "openvsx" | "file" | "unknown";
  /** The registry's address, for a registry or Open VSX; null when none is on record. */
  location: string | null;
}

/** An installed extension an update check asks a marketplace about. */
export interface InstalledExtension {
  id: string;
  version: string;
  /** Where it came from; absent for a copy the inventory has no record of. */
  origin?: InstalledOrigin | null;
}

/** An installed extension as an update check asks about it: its version and where it came from. */
export const asInstalled = (entry: {
  id: string;
  manifest: { version: string };
  provenance: InstalledOrigin | null;
}): InstalledExtension => ({
  id: entry.id,
  version: entry.manifest.version,
  origin: entry.provenance,
});

/** The same registry address, written either way (a trailing slash, a capitalized host). */
const sameRegistry = (one: string, other: string) =>
  one.replace(/\/+$/, "").toLowerCase() === other.replace(/\/+$/, "").toLowerCase();

/**
 * Whether a marketplace at `location` is the source an installed copy came from, and so may
 * offer it updates and list its versions. It takes two addresses to tell two sources apart: a
 * copy with no source on record -- an older inventory, a package installed from a file -- is
 * nobody's to contradict, and a marketplace that does not say where it is cannot be shown to be
 * somewhere else. Either way the answer here is yes, because refusing would leave an extension
 * with no marketplace willing to offer it the update it has.
 *
 * That is this function's answer, not the whole rule: a caller may be stricter, and Open VSX is.
 * It asks only about copies whose origin says `openvsx`, because it publishes a great many ids
 * that Yavin's registry also publishes, so "nothing on record" there is as likely to mean
 * another registry's extension as its own. Yavin's registry is the permissive one, and a copy
 * with nothing on record ends up its to offer.
 */
export function isOriginOf(
  location: string | null | undefined,
  origin: InstalledOrigin | null | undefined,
): boolean {
  if (!origin || origin.kind === "unknown" || origin.kind === "file") return true;
  if (!origin.location || !location) return true;
  return sameRegistry(location, origin.location);
}
