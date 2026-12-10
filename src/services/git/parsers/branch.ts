export interface Branch {
  name: string;
  detached: boolean;
  upstream: string;
  ahead: number;
  behind: number;
  /**
   * The branch has an upstream configured, but no ref for it exists here: it was deleted on
   * the remote and pruned, or it has never been fetched. Git reports exactly that -- an
   * upstream line with no counts to go with it (verified against a real repository) -- and
   * counting that as nought ahead and nought behind read as "synced" (GIT-7).
   */
  upstreamGone: boolean;
}

export function parseBranch(output: string): Branch {
  const field = (name: string) =>
    output
      .split("\n")
      .find((l) => l.startsWith(`# branch.${name} `))
      ?.slice(name.length + 10) ?? "";
  const ab = field("ab").match(/\+(\d+) -(\d+)/);
  const head = field("head");
  // Git's own porcelain v2 reports this exact literal, never a real branch name, when
  // HEAD is detached -- surfaced as an explicit flag, not left as a string a caller
  // would have to know to compare against.
  const detached = head === "(detached)";
  const upstream = field("upstream");
  return {
    name: detached ? "" : head,
    detached,
    upstream,
    ahead: Number(ab?.[1] ?? 0),
    behind: Number(ab?.[2] ?? 0),
    upstreamGone: upstream !== "" && ab === null,
  };
}

/**
 * How the branch stands against its upstream. `diverged` is the case that needs a
 * decision from the user: a fast-forward pull cannot resolve it. `gone` is the other one:
 * the upstream is configured but missing, so there is nothing to pull from or push to until
 * the branch is published again.
 */
export function divergence(
  branch: Branch,
): "unpublished" | "gone" | "synced" | "ahead" | "behind" | "diverged" {
  if (!branch.upstream) return "unpublished";
  if (branch.upstreamGone) return "gone";
  if (branch.ahead && branch.behind) return "diverged";
  if (branch.ahead) return "ahead";
  if (branch.behind) return "behind";
  return "synced";
}
