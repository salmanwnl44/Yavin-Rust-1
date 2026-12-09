/**
 * Language configuration (EXT-25): a VS Code extension's `language-configuration.json` as the
 * editor's own (Monaco's `LanguageConfiguration` shape, without importing Monaco) -- comments,
 * brackets, auto-closing and surrounding pairs, folding markers, the word pattern, indentation
 * and on-Enter rules. Data only, and nothing in it is trusted:
 *
 * - every string is bounded, every list is bounded;
 * - its regular expressions run in the window, on every keystroke, so each must compile, be at
 *   most 1000 characters, and have no unbounded quantifier over a group that itself repeats
 *   without bound (`(a+)+`, `(\w*\s?)*`: the shapes that backtrack exponentially). One that does
 *   not qualify is left out and said; the rest of the file still applies.
 */

export type IndentAction = 0 | 1 | 2 | 3;

export interface LanguageConfig {
  comments?: { lineComment?: string; blockComment?: [string, string] };
  brackets?: [string, string][];
  autoClosingPairs?: { open: string; close: string; notIn?: string[] }[];
  surroundingPairs?: { open: string; close: string }[];
  folding?: { markers?: { start: RegExp; end: RegExp }; offSide?: boolean };
  wordPattern?: RegExp;
  indentationRules?: {
    increaseIndentPattern: RegExp;
    decreaseIndentPattern: RegExp;
    indentNextLinePattern?: RegExp;
    unIndentedLinePattern?: RegExp;
  };
  onEnterRules?: {
    beforeText: RegExp;
    afterText?: RegExp;
    previousLineText?: RegExp;
    action: { indentAction: IndentAction; appendText?: string; removeText?: number };
  }[];
}

const MAX_PATTERN = 1000;
const MAX_LIST = 100;
/**
 * The longest line one of these patterns is applied to. Monaco runs the word pattern, the
 * indentation rules and the on-Enter rules on the line the cursor is on, as it is typed; past
 * this length the rule does not apply, so a minified or generated line is not scanned on every
 * keystroke however cheap the pattern looks.
 *
 * A thousand, not ten thousand: what these rules read is the shape of a line of code -- its
 * leading whitespace, its last brace -- and the limit is also what bounds a pattern whose cost
 * grows with the square or the cube of the line's length. A thousand characters of quadratic
 * matching is about a million steps; ten thousand would be a hundred million, which is a stall
 * on every keystroke from a pattern that no reading of its shape refuses.
 */
const MAX_LINE = 1_000;
/**
 * How long one match may take, in milliseconds. This is the thing that matters: the editor runs
 * these patterns once per keystroke, so a single match of four milliseconds is a visible stall
 * and a pattern that costs it is refused. What the probes take in total is not the measure --
 * a hundred cheap matches add up to nothing a user would feel.
 */
const MATCH_ALLOWANCE = 4;
/**
 * How long one pattern may be measured for, in milliseconds. The whole ladder below costs about
 * a millisecond for a pattern of the kind real language configurations use, so reaching a
 * hundred is itself the answer: the cost is in the pattern, and it is refused.
 */
const PROBE_BUDGET = 100;
/**
 * How long every pattern of one read may be measured for, together. Each pattern on its own is
 * bounded by {@link PROBE_BUDGET}, which bounds nothing about a hundred languages each
 * contributing ten patterns: that is where a start-up measured in seconds would come from. One
 * budget for the whole read, drawn down pattern by pattern; once it is spent the rest are
 * refused rather than measured, so the cost of checking never follows how much was contributed.
 * Every real configuration measured here draws about a millisecond.
 */
export const CHECK_BUDGET = 300;
/**
 * The probe lengths, each twice the one before it up to the longest line a pattern will ever be
 * given. The first is short enough that even a pattern which doubles per character costs about
 * 2^20 steps; doubling from there is what keeps a long match from ever being started, because a
 * length is only reached when half of it matched in comfortably less than one match's allowance.
 * A cost that shows only on a long line is then measured rather than reasoned about.
 */
const PROBE_LENGTHS = [20, 40, 80, 160, 320, 640, MAX_LINE];
/**
 * The most a path's counted repeats may multiply out to. `.{1,100}` four times over is no
 * nested repetition and holds no unbounded quantifier, and costs what four stars cost with a
 * hundred as the constant. Real language configurations count repeats in single digits when
 * they count them at all.
 */
const MAX_BOUNDED_PRODUCT = 1_000;
/**
 * The most unbounded quantifiers one path through a pattern may hold. Each one on the same path
 * multiplies the ways the engine can split a line between them, which is how a pattern that no
 * nested-repetition reading refuses -- `^.*.*.*.*=.*$` -- comes to cost the line's length raised
 * to a power. Counted per alternation branch, because branches are alternatives: the real CSS
 * word pattern holds five such repetitions and never two on one path. Four is above every real
 * language configuration measured here and well below where the cost begins to matter.
 */
const MAX_UNBOUNDED = 4;
const short = (value: unknown, max = 20): value is string =>
  typeof value === "string" && value.length > 0 && value.length <= max;

/**
 * Whether `source` repeats a group when that group can itself repeat -- the nested-quantifier
 * shape that backtracks exponentially. A counted repeat of two or more counts as a repetition
 * too: `(.*a){25}` costs what twenty-five nested stars cost, and only the `{n,}` form was
 * caught before. Conservative: it may refuse a harmless pattern, never accept such a one.
 */
export function nestedQuantifier(source: string): boolean {
  // For each open group: whether it contains an unbounded quantifier.
  const stack: boolean[] = [];
  let inClass = false;
  const unboundedAt = (i: number) => {
    const c = source[i];
    if (c === "*" || c === "+") return true;
    if (c === "{") {
      const m = /^\{(\d*)(,?)(\d*)\}/.exec(source.slice(i));
      if (!m) return false;
      // `{n,}` repeats without bound; `{n}` and `{n,m}` repeat n (or up to m) times, which is a
      // repetition as soon as it is more than one.
      if (m[2] === "," && m[3] === "") return true;
      const most = Number(m[3] || m[1] || "0");
      return most >= 2;
    }
    return false;
  };
  for (let i = 0; i < source.length; i++) {
    const c = source[i];
    if (c === "\\") {
      i++;
      continue;
    }
    if (inClass) {
      if (c === "]") inClass = false;
      continue;
    }
    if (c === "[") inClass = true;
    else if (c === "(") stack.push(false);
    else if (c === ")") {
      const inner = stack.pop() ?? false;
      if (inner && unboundedAt(i + 1)) return true;
      if (stack.length && (inner || unboundedAt(i + 1))) stack[stack.length - 1] = true;
    } else if (unboundedAt(i) && stack.length) stack[stack.length - 1] = true;
  }
  return false;
}

/**
 * A construct whose cost this module cannot reason about, or `null` for a pattern made only of
 * the ones it can. A backreference turns matching into a search that no linear engine performs;
 * a lookbehind is scanned backwards from every position; a repeat counted in the hundreds
 * multiplies whatever it repeats. None of the three belongs in a rule that runs on a keystroke.
 */
export function unsafeConstruct(source: string): string | null {
  let inClass = false;
  // One frame per open group: how many unbounded repetitions this branch holds, and the most any
  // branch of the group has held. A group contributes its worst branch to the branch holding it.
  const branches: { here: number; worst: number; counted: number; worstCounted: number }[] = [
    { here: 0, worst: 0, counted: 1, worstCounted: 1 },
  ];
  const frame = () => branches[branches.length - 1]!;
  for (let i = 0; i < source.length; i++) {
    const c = source[i];
    if (c === "\\") {
      const next = source[i + 1] ?? "";
      if (!inClass && /[1-9]/.test(next)) return "a backreference";
      if (!inClass && next === "k" && source[i + 2] === "<") return "a named backreference";
      i++;
      continue;
    }
    if (inClass) {
      if (c === "]") inClass = false;
      continue;
    }
    if (c === "[") inClass = true;
    else if (c === "(" && source.startsWith("(?<", i) && /[=!]/.test(source[i + 3] ?? ""))
      return "a lookbehind";
    else if (c === "(") branches.push({ here: 0, worst: 0, counted: 1, worstCounted: 1 });
    else if (c === "|") {
      const open = frame();
      open.worst = Math.max(open.worst, open.here);
      open.worstCounted = Math.max(open.worstCounted, open.counted);
      open.here = 0;
      open.counted = 1;
    } else if (c === ")") {
      if (branches.length > 1) {
        const closed = branches.pop()!;
        frame().here += Math.max(closed.worst, closed.here);
        frame().counted *= Math.max(closed.worstCounted, closed.counted);
      }
    } else if (c === "*" || c === "+") frame().here++;
    else if (c === "{") {
      const m = /^\{(\d*)(,?)(\d*)\}/.exec(source.slice(i));
      if (!m) continue;
      if (Math.max(Number(m[1] || 0), Number(m[3] || 0)) > 100)
        return "a repeat counted in the hundreds";
      if (m[2] === "," && m[3] === "") frame().here++;
      else {
        // `{n}` or `{n,m}`: it repeats what precedes it up to that many times, and repeats on
        // one path multiply.
        const most = Math.max(Number(m[3] || 0), Number(m[1] || 0));
        if (most >= 2) frame().counted *= most;
      }
    }
  }
  const root = branches[0]!;
  const unbounded = Math.max(root.worst, root.here);
  if (unbounded > MAX_UNBOUNDED) return `${unbounded} unbounded repetitions on one path through it`;
  const counted = Math.max(root.worstCounted, root.counted);
  if (counted > MAX_BOUNDED_PRODUCT)
    return `counted repeats that multiply out to ${counted} on one path through it`;
  return null;
}

/**
 * What a pattern costs on text made of its own characters, measured. The static reading above
 * knows the shapes it knows; this asks the engine itself, with strings of the kind that make a
 * backtracking pattern expensive -- a run of one character, two alternating, and the same with a
 * character the pattern will not accept at the end, which is what forces the engine to try every
 * way of splitting what came before.
 *
 * Bounded by construction: the longest probe is 20 characters, so even a pattern that doubles
 * per character costs about a million steps, and the walk stops as soon as the budget is gone.
 */
/**
 * How long one match takes, in milliseconds -- the least of `rounds` tries. A measurement can
 * carry a pause that belongs to the machine and not to the pattern, and such a pause only ever
 * makes a match look slower, so the smallest of a few tries is the honest reading. One try is
 * enough while the answer is comfortable; the suspicious text is measured again.
 */
function timed(regex: RegExp, text: string, rounds = 1): number {
  let least = Infinity;
  for (let round = 0; round < rounds; round++) {
    const before = performance.now();
    regex.test(text);
    least = Math.min(least, performance.now() - before);
  }
  return least;
}

/** What is left of a read's measuring time, shared by its patterns. */
export interface Budget {
  left: number;
}

export function probeFailure(regex: RegExp, budget?: Budget): string | null {
  if (budget && budget.left <= 0)
    return "the patterns of this read have taken too long to check (it could hang the editor)";
  const before = performance.now();
  const failure = probeOnce(regex);
  if (budget) budget.left -= performance.now() - before;
  return failure;
}

function probeOnce(regex: RegExp): string | null {
  const literals = new Set<string>();
  for (const c of regex.source) if (/[A-Za-z0-9_ \t.,;:(){}[\]<>/\\*+-]/.test(c)) literals.add(c);
  for (const c of "a0 _\t") literals.add(c);
  const alphabet = [...literals].slice(0, 4);
  const probe = new RegExp(regex.source, regex.flags.replace(/[gy]/g, ""));
  const started = performance.now();
  let slowest = 0;
  for (const length of PROBE_LENGTHS) {
    for (const [index, char] of alphabet.entries()) {
      const other = alphabet[(index + 1) % alphabet.length] ?? char;
      const runs = [
        char.repeat(length),
        (char + other).repeat(Math.ceil(length / 2)).slice(0, length),
      ];
      for (const run of runs) {
        // A character the pattern is unlikely to take, so a match must fail -- and a pattern
        // that backtracks has to prove it the long way.
        for (const text of [run, `${run}\u0000`]) {
          let took = timed(probe, text);
          // Only a cost that repeats counts: the text that looked slow is measured again, and
          // the least of those tries is what it is judged by.
          if (took > MATCH_ALLOWANCE / 2) took = Math.min(took, timed(probe, text, 3));
          slowest = Math.max(slowest, took);
          if (slowest > MATCH_ALLOWANCE)
            return "it takes too long on ordinary text (it could hang the editor)";
          // A real pattern's whole ladder costs about a millisecond. Spending this much of it
          // on one means the cost is in the pattern, not in the measuring.
          if (performance.now() - started > PROBE_BUDGET)
            return "it takes too long on ordinary text (it could hang the editor)";
        }
      }
    }
    // Whether to try twice the length. Half of one match's allowance keeps the next length's
    // worst match near that allowance, for the shapes the readings above let through. Past it
    // the pattern is refused rather than measured further: the longer lines are the ones it
    // would be slow on, and what cannot be measured safely is not accepted.
    if (slowest > MATCH_ALLOWANCE / 2)
      return "it takes too long on ordinary text (it could hang the editor)";
  }
  return null;
}

/**
 * A pattern that is not applied to a line longer than {@link MAX_LINE}. Monaco holds these
 * patterns and runs them itself, on every keystroke, so the limit travels with the pattern
 * rather than with a caller: `exec` and `test` answer "no match" for a line past the limit,
 * which is what an editor does with a line too long to indent-match anyway.
 */
export class LinePattern extends RegExp {
  override exec(text: string): RegExpExecArray | null {
    return text.length > MAX_LINE ? null : super.exec(text);
  }
  override test(text: string): boolean {
    return text.length > MAX_LINE ? false : super.test(text);
  }
}

/** A VS Code pattern (a string, or `{pattern, flags}`) as a RegExp, or why it is not used. */
export function patternOf(value: unknown, budget?: Budget): RegExp | string {
  const raw = value as { pattern?: unknown; flags?: unknown } | string | null;
  const source =
    typeof raw === "string" ? raw : raw && typeof raw.pattern === "string" ? raw.pattern : null;
  if (source === null) return "not a pattern";
  if (source.length > MAX_PATTERN) return `longer than ${MAX_PATTERN} characters`;
  if (nestedQuantifier(source)) return "a repetition of a repetition (it could hang the editor)";
  const construct = unsafeConstruct(source);
  if (construct) return `${construct} (it could hang the editor)`;
  const flags =
    typeof raw === "object" && raw && typeof raw.flags === "string"
      ? [...new Set(raw.flags.split(""))].filter((f) => "imsu".includes(f)).join("")
      : "";
  let regex: RegExp;
  try {
    regex = new LinePattern(source, flags);
  } catch (error) {
    return `it does not compile (${(error as Error).message})`;
  }
  // Last, the engine's own answer: what the shapes above do not cover, a measurement does.
  return probeFailure(regex, budget) ?? regex;
}

const pair = (value: unknown): [string, string] | null =>
  Array.isArray(value) && value.length === 2 && short(value[0]) && short(value[1])
    ? [value[0], value[1]]
    : null;

const INDENT: Record<string, IndentAction> = { none: 0, indent: 1, indentOutdent: 2, outdent: 3 };

/** A configuration file's JSON as the editor's configuration, with what was left out. */
export function languageConfigurationFrom(
  json: unknown,
  budget: Budget = { left: CHECK_BUDGET },
): {
  config: LanguageConfig;
  problems: string[];
} {
  const problems: string[] = [];
  const config: LanguageConfig = {};
  if (!json || typeof json !== "object" || Array.isArray(json))
    return { config, problems: ["The language configuration is not a JSON object."] };
  const raw = json as Record<string, unknown>;
  const regex = (value: unknown, what: string): RegExp | undefined => {
    const result = patternOf(value, budget);
    if (typeof result === "string") {
      problems.push(`${what}: ${result}`);
      return undefined;
    }
    return result;
  };

  const comments = raw.comments as Record<string, unknown> | undefined;
  if (comments && typeof comments === "object") {
    config.comments = {};
    if (short(comments.lineComment)) config.comments.lineComment = comments.lineComment;
    const block = pair(comments.blockComment);
    if (block) config.comments.blockComment = block;
  }
  if (Array.isArray(raw.brackets))
    config.brackets = raw.brackets
      .slice(0, MAX_LIST)
      .map(pair)
      .filter((p): p is [string, string] => !!p);
  const pairs = (value: unknown) =>
    (Array.isArray(value) ? value.slice(0, MAX_LIST) : [])
      .map((one) => {
        if (Array.isArray(one)) {
          const p = pair(one);
          return p ? { open: p[0], close: p[1] } : null;
        }
        const o = one as { open?: unknown; close?: unknown; notIn?: unknown } | null;
        if (!o || !short(o.open) || !short(o.close)) return null;
        const notIn = Array.isArray(o.notIn)
          ? o.notIn.filter((n): n is string => short(n, 30))
          : undefined;
        return notIn?.length
          ? { open: o.open, close: o.close, notIn }
          : { open: o.open, close: o.close };
      })
      .filter((one): one is { open: string; close: string; notIn?: string[] } => !!one);
  if (raw.autoClosingPairs !== undefined) config.autoClosingPairs = pairs(raw.autoClosingPairs);
  if (raw.surroundingPairs !== undefined)
    config.surroundingPairs = pairs(raw.surroundingPairs).map(({ open, close }) => ({
      open,
      close,
    }));

  const folding = raw.folding as
    { markers?: { start?: unknown; end?: unknown }; offSide?: unknown } | undefined;
  if (folding && typeof folding === "object") {
    config.folding = {};
    if (typeof folding.offSide === "boolean") config.folding.offSide = folding.offSide;
    if (folding.markers) {
      const start = regex(folding.markers.start, "folding.markers.start");
      const end = regex(folding.markers.end, "folding.markers.end");
      if (start && end) config.folding.markers = { start, end };
    }
  }
  if (raw.wordPattern !== undefined) {
    const word = regex(raw.wordPattern, "wordPattern");
    // Monaco needs it global to find every word.
    if (word)
      // Still a `LinePattern`: made global, the line limit travels with it.
      config.wordPattern = new LinePattern(
        word.source,
        word.flags.includes("g") ? word.flags : word.flags + "g",
      );
  }
  const indentation = raw.indentationRules as Record<string, unknown> | undefined;
  if (indentation && typeof indentation === "object") {
    const increase = regex(
      indentation.increaseIndentPattern,
      "indentationRules.increaseIndentPattern",
    );
    const decrease = regex(
      indentation.decreaseIndentPattern,
      "indentationRules.decreaseIndentPattern",
    );
    if (increase && decrease) {
      config.indentationRules = {
        increaseIndentPattern: increase,
        decreaseIndentPattern: decrease,
      };
      if (indentation.indentNextLinePattern !== undefined) {
        const next = regex(
          indentation.indentNextLinePattern,
          "indentationRules.indentNextLinePattern",
        );
        if (next) config.indentationRules.indentNextLinePattern = next;
      }
      if (indentation.unIndentedLinePattern !== undefined) {
        const un = regex(
          indentation.unIndentedLinePattern,
          "indentationRules.unIndentedLinePattern",
        );
        if (un) config.indentationRules.unIndentedLinePattern = un;
      }
    }
  }
  if (Array.isArray(raw.onEnterRules)) {
    config.onEnterRules = [];
    raw.onEnterRules.slice(0, MAX_LIST).forEach((one, index) => {
      const rule = one as Record<string, unknown> | null;
      const what = `onEnterRules[${index}]`;
      const action = rule?.action as Record<string, unknown> | undefined;
      const indentAction = typeof action?.indent === "string" ? INDENT[action.indent] : undefined;
      if (!rule || indentAction === undefined) {
        problems.push(`${what}: no action Yavin knows`);
        return;
      }
      const beforeText = regex(rule.beforeText, `${what}.beforeText`);
      if (!beforeText) return;
      const entry: NonNullable<LanguageConfig["onEnterRules"]>[number] = {
        beforeText,
        action: { indentAction },
      };
      if (rule.afterText !== undefined) {
        const after = regex(rule.afterText, `${what}.afterText`);
        if (!after) return;
        entry.afterText = after;
      }
      if (rule.previousLineText !== undefined) {
        const previous = regex(rule.previousLineText, `${what}.previousLineText`);
        if (!previous) return;
        entry.previousLineText = previous;
      }
      if (typeof action?.appendText === "string")
        entry.action.appendText = action.appendText.slice(0, 50);
      if (typeof action?.removeText === "number")
        entry.action.removeText = Math.max(0, Math.min(50, action.removeText));
      config.onEnterRules!.push(entry);
    });
  }
  for (const key of ["colorizedBracketPairs", "autoCloseBefore"])
    if (raw[key] !== undefined) problems.push(`${key}: not applied`);
  return { config, problems };
}
