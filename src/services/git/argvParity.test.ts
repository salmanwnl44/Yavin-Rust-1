import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import ts from "typescript";

/**
 * The Rust argv allow-list and the TypeScript that builds the argv, checked against each other.
 *
 * `src-tauri/src/git.rs` refuses any Git subcommand or flag it does not list, and `Repository`
 * is the only thing that sends one: `git_exec` is the single native command, and `validate_args`
 * runs on nothing else (Rust's own bookkeeping calls go straight to `run`, unvalidated). So the
 * two sides have to agree exactly, and until now nothing said so: a builder that grew a flag the
 * list does not know refused at runtime, in front of a user, and a list entry nothing builds was
 * permission granted for no reason and noticed by nobody.
 *
 * Both sides are **read out of the source**, never restated here: the allow-list from `git.rs`'s
 * own `const` rules and `rules_for` arms, the argv from `repository.ts`'s own calls, resolved
 * with TypeScript's type checker so that a subcommand or flag held in a variable (`[op,
 * "--skip"]`, `force ? "-D" : "-d"`) is read as the set of values it can have. A test that kept
 * its own list of flags would pass whatever those two did, which is the whole failure being
 * tested for. Every parse is guarded: an argv this test cannot read, or a rule array it cannot
 * find, fails rather than quietly shrinking what is compared.
 */

const app = fileURLToPath(new URL("../../../", import.meta.url));
/** The only file that builds a Git argv (`gitExec`'s callers). */
const BUILDERS = resolve(app, "src/services/git/repository.ts");
const ALLOW_LIST = resolve(app, "src-tauri/src/git.rs");

/** One subcommand's permitted flags: exact names, and the `--name=` forms matched by prefix. */
interface Rule {
  exact: Set<string>;
  prefixes: Set<string>;
}

/** The allow-list as `git.rs` declares it: `const` rule arrays, then `rules_for`'s match arms. */
function allowList(source: string): Map<string, Rule> {
  const arrays = new Map<string, Rule>();
  for (const [, name, body] of source.matchAll(
    /const ([A-Z_]+): &\[FlagRule\] = &\[([\s\S]*?)\];/g,
  )) {
    const rule: Rule = { exact: new Set(), prefixes: new Set() };
    for (const [, kind, flag] of body.matchAll(/\b(value_flag|prefix_flag|flag)\("([^"]+)"\)/g))
      (kind === "prefix_flag" ? rule.prefixes : rule.exact).add(flag);
    arrays.set(name, rule);
  }
  const body = /fn rules_for\([\s\S]*?\n\}/.exec(source);
  assert.ok(body, `rules_for is no longer in ${ALLOW_LIST}: re-target this test`);
  const rules = new Map<string, Rule>();
  for (const [, subcommand, name] of body[0].matchAll(/"([a-z-]+)" => ([A-Z_]+),/g)) {
    const rule = arrays.get(name);
    assert.ok(rule, `rules_for maps ${subcommand} to ${name}, which this test did not find`);
    rules.set(subcommand, rule);
  }
  return rules;
}

/** One `git_exec` argv a builder can produce: the subcommand, and the flags before its `--`. */
interface Argv {
  /** Every value the first token can have -- usually one, a union where it is held in a variable. */
  subcommands: string[];
  flags: Set<string>;
  /** Where it is built, for a failure to name. */
  at: string;
}

/** `node`'s string-literal values, or undefined when it is not made of string literals. */
function literals(checker: ts.TypeChecker, node: ts.Expression): string[] | undefined {
  if (ts.isParenthesizedExpression(node)) return literals(checker, node.expression);
  if (ts.isStringLiteralLike(node)) return [node.text];
  if (ts.isConditionalExpression(node)) {
    const whenTrue = literals(checker, node.whenTrue);
    const whenFalse = literals(checker, node.whenFalse);
    return whenTrue && whenFalse ? [...whenTrue, ...whenFalse] : undefined;
  }
  // Anything else -- a parameter, a variable holding Git's reported operation -- is whatever its
  // type says it can be, narrowing included, which is what the checker is here for.
  const type = checker.getTypeAtLocation(node);
  const parts = type.isUnion() ? type.types : [type];
  const values: string[] = [];
  for (const part of parts) {
    if (!part.isStringLiteral()) return undefined;
    if (part.value) values.push(part.value);
  }
  return values.length > 0 ? values : undefined;
}

/** The nearest function `node` is inside: the scope an argv is assembled in. */
function enclosingFunction(node: ts.Node): ts.Node | undefined {
  for (let at: ts.Node | undefined = node.parent; at; at = at.parent)
    if (ts.isFunctionLike(at)) return at;
  return undefined;
}

/**
 * What each position of an argv expression can hold: the array's own elements, and -- when the
 * argv is a variable built up a flag at a time -- everything pushed onto it in the same function.
 * `undefined` for a position that is not a string literal (a path, a branch name, a commit).
 */
function positions(
  checker: ts.TypeChecker,
  expression: ts.Expression,
): (string[] | undefined)[] | undefined {
  if (ts.isArrayLiteralExpression(expression))
    return expression.elements.map((element) =>
      ts.isSpreadElement(element) ? undefined : literals(checker, element),
    );
  if (!ts.isIdentifier(expression)) return undefined;
  const symbol = checker.getSymbolAtLocation(expression);
  const declaration = symbol?.valueDeclaration;
  if (
    !declaration ||
    !ts.isVariableDeclaration(declaration) ||
    !declaration.initializer ||
    !ts.isArrayLiteralExpression(declaration.initializer)
  )
    return undefined;
  const found = positions(checker, declaration.initializer);
  if (!found) return undefined;
  const scope = enclosingFunction(declaration);
  if (!scope) return undefined;
  const visit = (node: ts.Node): void => {
    if (
      ts.isCallExpression(node) &&
      ts.isPropertyAccessExpression(node.expression) &&
      (node.expression.name.text === "push" || node.expression.name.text === "unshift") &&
      ts.isIdentifier(node.expression.expression) &&
      checker.getSymbolAtLocation(node.expression.expression) === symbol
    )
      for (const argument of node.arguments)
        found.push(ts.isSpreadElement(argument) ? undefined : literals(checker, argument));
    ts.forEachChild(node, visit);
  };
  ts.forEachChild(scope, visit);
  return found;
}

/**
 * The private helpers every method's argv goes through: two that run it, and the probe whose exit
 * code is the answer. Each hands its own `args` parameter to `gitExec`, which is a forward rather
 * than an argv of its own -- the one argv that reaches `gitExec` directly is built in place.
 */
// `execute` is `run` keeping the whole `ToolOutput` (GIT-12.3); both reach `git_exec`, so both
// build an argv this test must read. A new one shows up here as "teach it that shape" rather
// than slipping past the allow-list, which is the point of the list being explicit.
const HELPERS = ["run", "runWithInput", "ok", "execute"];

/** Which argument of a call is the argv, by the name being called; -1 for calls that build none. */
function argvArgument(call: ts.CallExpression): number {
  const callee = call.expression;
  if (ts.isIdentifier(callee)) return callee.text === "gitExec" ? 1 : -1;
  if (
    !ts.isPropertyAccessExpression(callee) ||
    callee.expression.kind !== ts.SyntaxKind.ThisKeyword
  )
    return -1;
  return HELPERS.includes(callee.name.text) ? 0 : -1;
}

/** Whether this argv is one of `HELPERS` passing its caller's argv on, rather than a new one. */
function forwarded(checker: ts.TypeChecker, argument: ts.Expression): boolean {
  if (!ts.isIdentifier(argument)) return false;
  const declaration = checker.getSymbolAtLocation(argument)?.valueDeclaration;
  if (!declaration || !ts.isParameter(declaration)) return false;
  const helper = declaration.parent;
  return (
    ts.isMethodDeclaration(helper) &&
    ts.isIdentifier(helper.name) &&
    HELPERS.includes(helper.name.text)
  );
}

/** Every argv `repository.ts` can hand to `git_exec`. */
function builtArgv(): Argv[] {
  const configFile = resolve(app, "tsconfig.json");
  const { config } = ts.readConfigFile(configFile, (path) => readFileSync(path, "utf8"));
  const parsed = ts.parseJsonConfigFileContent(config, ts.sys, app);
  const program = ts.createProgram([BUILDERS], parsed.options);
  const checker = program.getTypeChecker();
  const source = program.getSourceFile(BUILDERS);
  assert.ok(source, `${BUILDERS} is not where this test expects the Git argv to be built`);
  const built: Argv[] = [];
  const visit = (node: ts.Node): void => {
    if (ts.isCallExpression(node)) {
      const which = argvArgument(node);
      const argument = which >= 0 ? node.arguments[which] : undefined;
      if (argument && !forwarded(checker, argument)) {
        const line = source.getLineAndCharacterOfPosition(argument.getStart()).line + 1;
        const at = `repository.ts:${line}`;
        const tokens = positions(checker, argument);
        assert.ok(tokens, `this test cannot read the argv built at ${at}: teach it that shape`);
        const [subcommands, ...rest] = tokens;
        assert.ok(subcommands, `the subcommand built at ${at} is not a string literal`);
        const flags = new Set(
          rest
            .flatMap((position) => position ?? [])
            // A literal `--` ends the flags and begins the paths; every flag is a literal here,
            // so a value that happens to look like one would be reported as an unknown flag
            // rather than passed over.
            .filter((token) => token.startsWith("-") && token !== "--"),
        );
        built.push({ subcommands, flags, at });
      }
    }
    ts.forEachChild(node, visit);
  };
  ts.forEachChild(source, visit);
  return built;
}

/** Both sides, read once: parsing the allow-list is cheap, building the program is not. */
let read: { rules: Map<string, Rule>; argv: Argv[] } | undefined;
function sides() {
  return (read ??= { rules: allowList(readFileSync(ALLOW_LIST, "utf8")), argv: builtArgv() });
}

test("the allow-list and the argv builders were both read, not assumed", () => {
  // A parse that quietly matched nothing would make every assertion below vacuous.
  const { rules, argv } = sides();
  assert.ok(rules.size > 25, `only ${rules.size} subcommands read out of git.rs`);
  assert.ok(argv.length > 50, `only ${argv.length} argv read out of repository.ts`);
  assert.ok(
    argv.some((one) => one.flags.size > 0),
    "no flags at all were read out of the builders",
  );
});

test("every subcommand the builders send is one the allow-list permits", () => {
  const { rules, argv } = sides();
  const missing = argv
    .flatMap((one) => one.subcommands.map((subcommand) => ({ subcommand, at: one.at })))
    .filter((one) => !rules.has(one.subcommand))
    .map((one) => `${one.subcommand} (${one.at})`);
  assert.deepEqual(missing, [], "add these to rules_for in git.rs, or they refuse at runtime");
});

test("every subcommand the allow-list permits is one the builders send", () => {
  const { rules, argv } = sides();
  const sent = new Set(argv.flatMap((one) => one.subcommands));
  const dead = [...rules.keys()].filter((subcommand) => !sent.has(subcommand));
  assert.deepEqual(
    dead,
    [],
    "nothing builds these: remove them from git.rs rather than grant them",
  );
});

test("every flag the builders send is one the allow-list permits for that subcommand", () => {
  const { rules, argv } = sides();
  const refused: string[] = [];
  for (const one of argv)
    for (const subcommand of one.subcommands) {
      const rule = rules.get(subcommand);
      if (!rule) continue; // Reported by the subcommand test above.
      for (const flag of one.flags)
        if (!rule.exact.has(flag) && ![...rule.prefixes].some((start) => flag.startsWith(start)))
          refused.push(`${subcommand} ${flag} (${one.at})`);
    }
  assert.deepEqual(refused, [], "git.rs refuses these today, so the operation fails at runtime");
});

test("every flag the allow-list permits is one the builders send", () => {
  const { rules, argv } = sides();
  const sent = new Map<string, Set<string>>();
  for (const one of argv)
    for (const subcommand of one.subcommands) {
      const flags = sent.get(subcommand) ?? new Set<string>();
      for (const flag of one.flags) flags.add(flag);
      sent.set(subcommand, flags);
    }
  const dead: string[] = [];
  for (const [subcommand, rule] of rules) {
    const flags = [...(sent.get(subcommand) ?? [])];
    for (const flag of rule.exact) if (!flags.includes(flag)) dead.push(`${subcommand} ${flag}`);
    for (const prefix of rule.prefixes)
      if (!flags.some((flag) => flag.startsWith(prefix))) dead.push(`${subcommand} ${prefix}`);
  }
  assert.deepEqual(
    dead,
    [],
    "nothing builds these: remove them from git.rs rather than grant them",
  );
});
