/**
 * The dedicated three-way conflict editor's **view-model** (WS10). It composes the pure conflict
 * engine (`conflict.ts`) with injected Git/document operations so the editor view stays a thin
 * renderer and the logic is testable without a DOM. It never owns Git or document state: it reads
 * the three sides and the result through injected functions, tracks a per-region **choice** (so a
 * resolution is revisable and a region is never silently resolved), computes the resolved Result
 * from the *original* parse (manual edits happen in the normal editor, not here), and completes a
 * resolution only through the existing apply path + the index-verifying `resolveFile`.
 *
 * Safety: `complete()` revalidates the file against what was loaded (refusing a stale resolution),
 * refuses while any region is undecided (markers would remain), writes the Result through the
 * injected apply path (DocumentService / guarded write — never a raw FS write here), then stages
 * and verifies the index. A stale/obsolete load is dropped via a token, and listeners are the
 * caller's to dispose.
 */
import {
  applyResolutions,
  classifyConflict,
  fileLevelChoices,
  parseConflicts,
  resolutionProgress,
  type Choice,
  type ConflictClassification,
  type ConflictRegion,
  type FileLevelChoice,
  type ParsedConflicts,
} from "./conflict.ts";

/** The three content sides, each `null` when that index stage/side does not exist. */
export interface ConflictSides {
  readonly current: string | null; // ours, stage 2
  readonly incoming: string | null; // theirs, stage 3
  readonly base: string | null; // common ancestor, stage 1
}

export type SessionStatus = "loading" | "ready" | "completing" | "done" | "error";

export interface ConflictSessionState {
  readonly status: SessionStatus;
  readonly path: string;
  readonly classification: ConflictClassification | null;
  readonly sides: ConflictSides;
  readonly regions: readonly ConflictRegion[];
  readonly choices: ReadonlyMap<number, Choice>;
  /** The Result text as resolved so far (unchosen regions keep their markers). */
  readonly resultText: string;
  readonly progress: { total: number; resolved: number; unresolved: number };
  /** True when every region has a non-manual choice (no markers remain) — safe to complete. */
  readonly ready: boolean;
  readonly error: string | null;
}

export interface ConflictSessionDeps {
  readonly path: string;
  /** The Git status code (`index`+`worktree`, e.g. `"UU"`) — the source of truth for the type. */
  readonly code: string;
  /** The current working-tree/document text (with markers). */
  readonly loadResult: () => Promise<string>;
  /** One side's content; rejects when that side/stage is unavailable (e.g. no base). */
  readonly loadSide: (side: "current" | "incoming" | "base") => Promise<string>;
  /** Re-read the live text just before completing, to refuse a stale resolution. */
  readonly liveResult: () => Promise<string>;
  /** Write the resolved text through the existing apply path (DocumentService / guarded write). */
  readonly apply: (text: string) => Promise<void>;
  /** Stage the resolved file and verify no unmerged index stage remains (`Repository.resolveFile`). */
  readonly stageResolved: () => Promise<void>;
  /**
   * Stages the working-tree file as it is -- `git add -- <path>` (GIT-11.3).
   *
   * Injected like every other operation, so the session stays free of Git and filesystem access.
   */
  readonly keepFile: () => Promise<void>;
  /**
   * Takes the file out of the index -- `git rm --cached -- <path>` -- and, when `fromDisk`, also
   * removes it from the working tree (GIT-11.3).
   *
   * `--cached` and never a bare `rm`: the allow-list is unchanged by this flow, and the
   * working-tree half goes through the existing `delete_path` so a delete is one act the user can
   * take back.
   */
  readonly removeFromIndex: (fromDisk: boolean) => Promise<void>;
}

export interface ConflictSession {
  getState(): ConflictSessionState;
  subscribe(listener: () => void): () => void;
  /** Choose a side for a region (revisable); `manual` keeps its markers for editing in the editor. */
  choose(regionIndex: number, choice: Choice): void;
  /** Whether a side's action is available (the side exists). */
  canAccept(choice: Choice): boolean;
  /** Validate, write the Result, stage, and verify the index. Resolves true on success. */
  complete(): Promise<boolean>;
  /**
   * Resolves a conflict that has no regions to merge, by one of `fileLevelChoices` (GIT-11.3).
   *
   * Resolves true on success. Refuses a choice the classification does not offer, so the row's
   * buttons and the editor's cannot ask for something the table does not allow.
   */
  resolveFileLevel(choice: FileLevelChoice): Promise<boolean>;
  dispose(): void;
}

export function createConflictSession(deps: ConflictSessionDeps): ConflictSession {
  let disposed = false;
  let token = 0;
  const listeners = new Set<() => void>();
  let original: ParsedConflicts = { segments: [], regions: [] };
  let originalText = "";
  const choices = new Map<number, Choice>();

  let state: ConflictSessionState = {
    status: "loading",
    path: deps.path,
    classification: classifyConflict(deps.code),
    sides: { current: null, incoming: null, base: null },
    regions: [],
    choices,
    resultText: "",
    progress: { total: 0, resolved: 0, unresolved: 0 },
    ready: false,
    error: null,
  };

  const emit = () => {
    for (const listener of [...listeners])
      try {
        listener();
      } catch {
        /* a listener's failure is not the session's */
      }
  };

  const recompute = (status: SessionStatus = state.status, error: string | null = state.error) => {
    const resultText = applyResolutions(original, choices);
    const progress = resolutionProgress(original, choices);
    state = {
      ...state,
      status,
      regions: original.regions,
      choices,
      resultText,
      progress,
      // A file-level conflict is ready from the start: there is nothing to resolve region by
      // region, only a choice to make (GIT-11.3). Before this, `ready` needed at least one
      // region, so `complete()` was unreachable for a both-deleted conflict and Continue stayed
      // disabled for the whole merge.
      ready: fileLevel ? true : progress.total > 0 && progress.unresolved === 0,
      error,
    };
    emit();
  };

  const classification = state.classification;
  const wantsSide = (side: "current" | "incoming" | "base"): boolean =>
    classification ? classification.sides[side] : true;
  /** Whether this conflict is resolved by a choice about the whole file (GIT-11.3). */
  const fileLevel = classification?.fileLevel === true;

  // Load the result text and the available sides; a newer load supersedes this one.
  const load = async () => {
    const mine = ++token;
    try {
      const [result, current, incoming, base] = await Promise.all([
        deps.loadResult(),
        wantsSide("current") ? deps.loadSide("current").catch(() => null) : Promise.resolve(null),
        wantsSide("incoming") ? deps.loadSide("incoming").catch(() => null) : Promise.resolve(null),
        wantsSide("base") ? deps.loadSide("base").catch(() => null) : Promise.resolve(null),
      ]);
      if (disposed || mine !== token) return;
      originalText = result;
      original = parseConflicts(result);
      state = { ...state, sides: { current, incoming, base } };
      recompute("ready", null);
    } catch (error) {
      if (disposed || mine !== token) return;
      recompute("error", error instanceof Error ? error.message : String(error));
    }
  };
  void load();

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    canAccept(choice) {
      if (choice === "manual") return true;
      if (choice === "both") return wantsSide("current") && wantsSide("incoming");
      if (choice === "base") return state.sides.base !== null;
      if (choice === "current") return wantsSide("current");
      return wantsSide("incoming"); // "incoming"
    },
    choose(regionIndex, choice) {
      if (!original.regions[regionIndex]) return;
      choices.set(regionIndex, choice);
      recompute();
    },
    async complete() {
      if (!state.ready) {
        recompute("error", "Resolve every conflict region before completing.");
        return false;
      }
      const mine = ++token;
      recompute("completing", null);
      try {
        // Refuse a stale resolution: the file must still read as it did when loaded.
        const live = await deps.liveResult();
        if (live !== originalText) {
          if (!disposed && mine === token)
            recompute(
              "error",
              "The file changed since the conflict editor opened. Reopen it to review the new state.",
            );
          return false;
        }
        await deps.apply(state.resultText);
        await deps.stageResolved();
        if (disposed || mine !== token) return true;
        recompute("done", null);
        return true;
      } catch (error) {
        if (!disposed && mine === token)
          recompute("error", error instanceof Error ? error.message : String(error));
        return false;
      }
    },
    async resolveFileLevel(choice) {
      const type = state.classification?.type;
      const allowed = type ? fileLevelChoices(type, original.regions.length > 0) : [];
      if (!allowed.includes(choice)) {
        recompute("error", `This conflict cannot be resolved by "${choice}".`);
        return false;
      }
      const mine = ++token;
      recompute("completing", null);
      try {
        // The staleness re-check applies to the choices that write the working tree: a file whose
        // bytes changed since the editor opened is one the user has not seen. `confirm-deletion`
        // skips it -- both sides deleted the file, so there is nothing on disk to have changed,
        // and reading it would fail rather than detect anything.
        if (choice !== "confirm-deletion") {
          const live = await deps.liveResult().catch(() => null);
          // `null` means the file is not there to read, which for a delete-side conflict is the
          // expected state rather than a change: only a file that *is* readable is compared.
          if (live !== null && live !== originalText) {
            if (!disposed && mine === token)
              recompute(
                "error",
                "The file changed since the conflict editor opened. Reopen it to review the new state.",
              );
            return false;
          }
        }
        switch (choice) {
          // Both sides deleted it: agreeing takes it out of the index, and there is no file.
          case "confirm-deletion":
            await deps.removeFromIndex(false);
            break;
          // The file on disk is the answer: stage it as it is.
          case "keep-file":
            await deps.keepFile();
            break;
          // The deletion is the answer: out of the index and off the disk.
          case "delete-file":
            await deps.removeFromIndex(true);
            break;
          // Two whole sides and no way to merge them in place: one is taken whole, through the
          // same write-then-stage path the panel's Ours and Theirs use.
          case "keep-ours":
          case "keep-theirs": {
            const side = choice === "keep-ours" ? "current" : "incoming";
            const text = await deps.loadSide(side);
            await deps.apply(text);
            await deps.stageResolved();
            break;
          }
        }
        if (disposed || mine !== token) return true;
        recompute("done", null);
        return true;
      } catch (error) {
        if (!disposed && mine === token)
          recompute("error", error instanceof Error ? error.message : String(error));
        return false;
      }
    },
    dispose() {
      disposed = true;
      token++;
      listeners.clear();
    },
  };
}
