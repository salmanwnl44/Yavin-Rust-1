/**
 * Naming and comparing folders, on the UI side.
 *
 * Two spellings of the same folder reach Yavin all the time -- one typed with backslashes,
 * one handed back by a dialog -- and anything that remembers something per folder has to
 * treat those as one folder. The native side folds the same way (`src-tauri/src/paths.rs`),
 * so what the UI considers "the same folder" cannot drift from what the session file does.
 */

import { unprefixed } from "./resource.ts";

/**
 * A comparison key for a folder: `/` separators, no extended-length prefix, ASCII case folded,
 * no trailing separator, and `/` rather than empty for a root. Folded on every platform,
 * unlike a `ResourceId` (`resource.ts`): these keys are what the session and trust files were
 * written with.
 *
 * Only ASCII case, because `toLowerCase` maps characters Windows keeps apart onto one key --
 * U+212A KELVIN SIGN onto `k`, `İ` onto `i` and a combining dot -- and a trust decision keyed
 * that way covered a folder the user never saw. A folder whose path has non-ASCII capitals
 * (`Café`) keys differently than it did before this rule, so it is asked about once more.
 *
 * The native `normalise` must produce exactly the same keys. Both are checked against
 * `folderKeys.fixtures.json`, so the two cannot drift apart without a test failing.
 */
export function folderKey(path: string): string {
  return (
    unprefixed(path)
      .replace(/[A-Z]/g, (letter) => letter.toLowerCase())
      .replace(/\/+$/, "") || "/"
  );
}

/** The last segment, for naming a folder without showing its whole path. */
export function folderName(path: string | null | undefined): string {
  if (!path) return "";
  const parts = path.replace(/[\\/]+$/, "").split(/[\\/]/);
  return parts[parts.length - 1] || path;
}

/** Everything above the last segment, shown next to the name so two "src"s can be told apart. */
export function parentPath(path: string | null | undefined): string {
  if (!path) return "";
  const trimmed = path.replace(/[\\/]+$/, "");
  const cut = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  return cut > 0 ? trimmed.slice(0, cut) : "";
}
