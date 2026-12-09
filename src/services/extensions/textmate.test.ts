/**
 * EXT-25: TextMate grammars and language configuration -- data from extensions, applied within
 * bounds. The grammars here are written for the test; the benchmark runs real ones
 * (`scripts/openvsx-benchmark.mjs`).
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import { createTokenizer, parsePlist, SCOPE_TOKENS, DOCUMENT_MS } from "./textmate.ts";
import {
  CHECK_BUDGET,
  languageConfigurationFrom,
  nestedQuantifier,
  patternOf,
  unsafeConstruct,
} from "./languageConfiguration.ts";

const GRAMMAR = JSON.stringify({
  scopeName: "source.demo",
  patterns: [
    { match: "//.*$", name: "comment.line.double-slash.demo" },
    { match: "\\b(fun|val)\\b", name: "keyword.control.demo" },
    { begin: '"', end: '"', name: "string.quoted.double.demo" },
    { match: "\\b\\d+\\b", name: "constant.numeric.demo" },
    { match: "(?<=fun )\\w+", name: "entity.name.function.demo" },
  ],
});

const tokensOf = (line: number[]) => {
  const out: [number, number, string][] = [];
  for (let i = 0; i < line.length; i += 3)
    out.push([line[i], line[i + 1], SCOPE_TOKENS[line[i + 2]]]);
  return out;
};

test("a grammar's tokens are the editor's tokens for their scopes", () => {
  // A clock that does not move: what this test is about is the tokens, and the tokenizer's time
  // budget would otherwise make the answer depend on how busy the machine is.
  const tokenizer = createTokenizer(
    [{ scopeName: "source.demo", path: "demo.tmLanguage.json", text: GRAMMAR }],
    () => 0,
    60_000,
  );
  assert.deepEqual(tokenizer.problems, []);
  const { lines } = tokenizer.tokenize("source.demo", 'fun main() // hi\nval x = "a\nb" + 42');
  // The budgets are out of the way (a clock that does not move, a minute for a line), because
  // what this test is about is the tokens. What the budgets do is covered by "tokenizing is
  // bounded", which drives both with values of its own.
  assert.deepEqual(tokensOf(lines[0]), [
    [0, 3, "keyword"],
    [4, 4, "function"],
    [11, 5, "comment"],
  ]);
  // A string spanning lines carries its state to the next line.
  assert.deepEqual(
    tokensOf(lines[1]).map((t) => t[2]),
    ["keyword", "string"],
  );
  assert.deepEqual(tokensOf(lines[2]), [
    [0, 2, "string"],
    [5, 2, "number"],
  ]);
});

test("property-list grammars (.tmLanguage) are read; a broken grammar is said, not fatal", () => {
  const plist = `<?xml version="1.0"?><!DOCTYPE plist><plist version="1.0"><dict>
    <key>scopeName</key><string>source.p</string>
    <key>patterns</key><array><dict><key>match</key><string>&lt;\\w+&gt;</string><key>name</key><string>entity.name.tag.p</string></dict></array>
  </dict></plist>`;
  assert.deepEqual(parsePlist(plist), {
    scopeName: "source.p",
    patterns: [{ match: "<\\w+>", name: "entity.name.tag.p" }],
  });
  const tokenizer = createTokenizer([
    { scopeName: "source.p", path: "p.tmLanguage", text: plist },
    { scopeName: "source.bad", path: "bad.json", text: "{ not json" },
  ]);
  assert.equal(tokenizer.problems.length, 1);
  assert.match(tokenizer.problems[0], /source\.bad/);
  assert.deepEqual(tokensOf(tokenizer.tokenize("source.p", "a <b> c").lines[0]), [[2, 3, "tag"]]);
  assert.throws(() => tokenizer.tokenize("source.bad", "x"), /no grammar/i);
});

test("tokenizing is bounded: an endless document stops at the time limit, partial", () => {
  const tokenizer = createTokenizer([
    { scopeName: "source.demo", path: "demo.json", text: GRAMMAR },
  ]);
  let clock = 0;
  const slow = createTokenizer(
    [{ scopeName: "source.demo", path: "demo.json", text: GRAMMAR }],
    () => (clock += 100),
  );
  const text = Array.from({ length: 1000 }, () => "fun f 1").join("\n");
  const fast = tokenizer.tokenize("source.demo", text);
  assert.equal(fast.lines.length, 1000);
  const cut = slow.tokenize("source.demo", text);
  assert.equal(cut.partial, true);
  assert.ok(cut.lines.length <= DOCUMENT_MS / 100 + 1, String(cut.lines.length));
  // A line longer than the limit is left plain.
  const long = tokenizer.tokenize("source.demo", "fun " + "x".repeat(6000));
  assert.deepEqual(long.lines[0], []);
  assert.equal(long.partial, true);
});

test("language configuration: the editor's shape; risky or broken patterns are left out and said", () => {
  const { config, problems } = languageConfigurationFrom({
    comments: { lineComment: "//", blockComment: ["/*", "*/"] },
    brackets: [["{", "}"], ["(", ")"], ["bad"]],
    autoClosingPairs: [
      { open: "{", close: "}" },
      { open: '"', close: '"', notIn: ["string"] },
      ["[", "]"],
    ],
    surroundingPairs: [["(", ")"]],
    folding: { markers: { start: "^\\s*//#region", end: "^\\s*//#endregion" } },
    wordPattern: "(-?\\d*\\.\\d\\w*)|([^\\s]+)",
    indentationRules: { increaseIndentPattern: "^.*\\{[^}]*$", decreaseIndentPattern: "^\\s*\\}" },
    onEnterRules: [
      {
        beforeText: "^\\s*/\\*\\*(?!/)([^*]|\\*(?!/))*$",
        action: { indent: "indentOutdent", appendText: " * " },
      },
      { beforeText: "(a+)+$", action: { indent: "indent" } },
      { beforeText: "x", action: { indent: "sideways" } },
    ],
  });
  assert.deepEqual(config.comments, { lineComment: "//", blockComment: ["/*", "*/"] });
  assert.deepEqual(config.brackets, [
    ["{", "}"],
    ["(", ")"],
  ]);
  assert.deepEqual(config.autoClosingPairs, [
    { open: "{", close: "}" },
    { open: '"', close: '"', notIn: ["string"] },
    { open: "[", close: "]" },
  ]);
  assert.ok(config.folding?.markers?.start.test("  //#region x"));
  assert.ok(config.wordPattern?.global, "the word pattern is global, as the editor needs");
  assert.ok(config.indentationRules?.increaseIndentPattern.test("if (x) {"));
  assert.equal(config.onEnterRules?.length, 1);
  assert.equal(config.onEnterRules?.[0].action.indentAction, 2);
  assert.equal(problems.length, 2, problems.join("; "));
  assert.match(problems.join("; "), /repetition of a repetition/);
});

test("nested repetition is refused; bounded and simple ones are not", () => {
  for (const risky of [
    "(a+)+",
    "(\\w*\\s?)*",
    "((ab)*c)+",
    "(x{2,})*",
    "(?:a|b+)+",
    // A counted repeat of more than one is a repetition as well: this one takes a third of a
    // second on 24 characters, and `(.*a){25}` seconds.
    "(a{1,3})+",
    "(.*a){25}",
  ])
    assert.ok(nestedQuantifier(risky), risky);
  for (const fine of [
    "(a+)?",
    "(ab)+",
    "[(+]+",
    "\\(a+\\)+",
    "(a{1})+",
    "^\\s*\\}",
    "(-?\\d*\\.\\d\\w*)|([^\\s]+)",
  ])
    assert.ok(!nestedQuantifier(fine), fine);
  assert.equal(typeof patternOf("("), "string");
  assert.equal(typeof patternOf("x".repeat(1001)), "string");
  assert.ok(patternOf({ pattern: "a", flags: "ig" }) instanceof RegExp);
});

test("a pattern that can hang the editor is refused, by shape or by measurement", () => {
  // Every one of these takes from a tenth of a second to seconds on two dozen characters, which
  // is what a keystroke would cost on a line of that text.
  for (const dangerous of [
    "^(a|a)*$",
    "(.*a){25}",
    "(a+)+$",
    "(x+x+)+y",
    "(\\w+\\s?)*$",
    "^(\\s*\\w+)+:$",
    "(a{1,3})+b",
  ]) {
    const refused = patternOf(dangerous);
    assert.equal(typeof refused, "string", `${dangerous} should be refused`);
    assert.match(refused as string, /hang the editor/);
  }
  // A construct whose cost cannot be read off the pattern is refused by name.
  assert.match(patternOf("(a)\\1+") as string, /backreference/);
  assert.match(patternOf("(?<=foo)bar") as string, /lookbehind/);
  assert.match(patternOf("a{500}") as string, /counted in the hundreds/);
});

test("a cost that only shows on a long line is refused too", () => {
  // No repetition inside a repetition, four unbounded repetitions and no counted ones, so every
  // reading of the shape lets these through -- and they cost a tenth of a second to a second on
  // a line of a thousand characters, which is what a keystroke would cost.
  for (const slow of ["^.*.*.*x$", "^.*.*.*.*x$"]) {
    assert.match(patternOf(slow) as string, /hang the editor/, slow);
  }
  // Counted repeats multiply along a path as well, with their counts as the factors.
  assert.match(patternOf("^.{1,100}.{1,100}.{1,100}.{1,100}x$") as string, /multiply out to/);
  assert.match(patternOf("^a{50}b{50}c{50}$") as string, /multiply out to/);
  // A count of one, or a single counted repeat, is no multiplication.
  assert.equal(unsafeConstruct("^a{1}b{1}c{1}d{1}e{1}f{1}$"), null);
  assert.equal(unsafeConstruct("^\\s*\\w{1,20}:$"), null);
});

test("repetitions that multiply along one path are refused; alternatives are not", () => {
  // No nested repetition here, and each one is cheap on twenty characters -- but on a line they
  // multiply, which is the cost the line limit alone does not bound.
  for (const many of ["^.*.*.*.*=.*$", "^\\s*\\s*\\s*\\s*\\s*x$", "(a*)(b*)(c*)(d*)(e*)$"]) {
    assert.match(patternOf(many) as string, /on one path/, many);
  }
  // Alternation branches are alternatives, not a path: the real CSS word pattern holds five such
  // repetitions and never two in one branch.
  assert.equal(unsafeConstruct("(a*)|(b*)|(c*)|(d*)|(e*)|(f*)"), null);
  assert.equal(
    unsafeConstruct("(#?-?\\d*\\.\\d\\w*%?)|(::?[\\w-]*(?=[^,{;]*[,{]))|(([@#.!])?[\\w-?]+%?)"),
    null,
  );
});

test("the patterns real language configurations use are still accepted", () => {
  // Measured, so a slow machine does not change the answer: every one of these matches in
  // hundredths of a millisecond, three orders of magnitude inside the allowance.
  // The word patterns, indentation rules and on-Enter rules of the languages Yavin ships with
  // or has been pointed at: TypeScript, Python, Markdown, Ruby, YAML, C, CSS, Lua, Rust.
  const real = [
    "(-?\\d*\\.\\d\\w*)|([^\\`\\~\\!\\@\\#\\%\\^\\&\\*\\(\\)\\-\\=\\+\\[\\{\\]\\}\\\\\\|\;\\:\\'\\\"\\,\\.\\<\\>\\/\\?\\s]+)",
    "^\\s*(class|def|elif|else|except|finally|for|if|try|while|with|async\\s+def)\\b.*:\\s*$",
    "^\\s*#?\\s*(region|endregion)\\b",
    "^\\s*[\\*\\+\\-]\\s+.*$",
    "^(.*\\*/)?\\s*\\}.*$",
    "^((?!\\/\\/).)*(\\{[^}\"'`]*|\\([^)\"'`]*|\\[[^\\]\"'`]*)$",
    "^\\s*((begin|class|def|else|elsif|ensure|for|if|module|rescue|unless|until|when|while)|(.*\\sdo\\b))\\b[^\\{;]*$",
    "^\\s*.*(:|-) ?(&amp;\\w+)?$",
    "^\\s*\\*(?!\\/)",
    "^\\s*(local\\s+)?function\\b.*$",
    "^\\s*[\\*\\+\\-]\\s+.*$",
    "^(.*\\*/)?\\s*\\}.*$",
    "^.*\\{[^}\"']*$",
    "^\\s*(pub\\s+)?(fn|impl|mod|struct|enum|union|trait|match|if|else|while|for|loop)\\b.*\\{\\s*$",
    "[a-zA-Z_][a-zA-Z0-9_]*",
    "(#?-?\\d*\\.\\d\\w*%?)|(::?[\\w-]*(?=[^,{;]*[,{]))|(([@#.!])?[\\w-?]+%?)|([@#!.])",
  ];
  for (const source of real) {
    const made = patternOf(source);
    assert.ok(made instanceof RegExp, `${source} should be accepted, got ${String(made)}`);
  }
});

test("a pattern is not applied to a line too long to be worth matching", () => {
  const word = patternOf("\\w+") as RegExp;
  assert.ok(word.test("a line of ordinary length"));
  // Past the cap the rule simply does not apply: the editor keeps typing.
  assert.equal(word.test("a".repeat(1_001)), false);
  assert.equal(word.exec("a".repeat(1_001)), null);
  assert.ok(word.exec("a".repeat(999)));
});

test("a refused pattern costs one rule, not the configuration", () => {
  const { config, problems } = languageConfigurationFrom({
    comments: { lineComment: "//" },
    wordPattern: "^(a|a)*$",
    indentationRules: { increaseIndentPattern: "\\{$", decreaseIndentPattern: "^\\s*\\}" },
  });
  assert.equal(config.wordPattern, undefined, "the one bad rule is left out");
  assert.equal(config.comments?.lineComment, "//");
  assert.ok(config.indentationRules?.increaseIndentPattern.test("if (x) {"));
  assert.equal(problems.length, 1, problems.join("; "));
  assert.match(problems[0]!, /wordPattern/);
});

test("checking patterns costs the same whatever is contributed", () => {
  // One hostile language configuration is bounded by its own measurement. A hundred of them, or
  // one with a hundred rules, would not be -- so the read has one budget, and once it is spent
  // the rest are refused instead of measured.
  const budget = { left: CHECK_BUDGET };
  const started = performance.now();
  let refused = 0;
  for (let language = 0; language < 50; language++) {
    const read = languageConfigurationFrom(
      {
        wordPattern: "^(a|a)*$",
        indentationRules: {
          increaseIndentPattern: "^(b|b)*$",
          decreaseIndentPattern: "^(c|c)*$",
        },
      },
      budget,
    );
    assert.equal(read.config.wordPattern, undefined);
    refused += read.problems.length;
  }
  const took = performance.now() - started;
  assert.equal(refused, 150, "every rule of every configuration was refused");
  assert.ok(took < CHECK_BUDGET * 4, `checking 150 rules took ${took.toFixed(0)}ms`);

  // A real configuration read on its own still gets the whole budget.
  const own = languageConfigurationFrom({ wordPattern: "[a-zA-Z_][a-zA-Z0-9_]*" });
  assert.ok(own.config.wordPattern instanceof RegExp);
  assert.deepEqual(own.problems, []);
});
