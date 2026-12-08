import assert from "node:assert/strict";
import { test } from "node:test";
import { assemble, check } from "./check-host-js.mjs";

const files = {
  "bootstrap.js": [
    "(() => {",
    "  const init = __YAVIN_INIT__;",
    "// <yavin-platform>",
    "  const shared = 1;",
    "// </yavin-platform>",
    "/*__YAVIN_VSCODE__*/",
    "  return [init, shared, web, intl, vscode];",
    "})();",
  ].join("\n"),
  "web.js": "  const web = 1;",
  "intl.js": "  const intl = web;",
  "vscode.js": "  const vscode = intl;",
  "worker.js": [
    "(() => {",
    "  const init = __YAVIN_WORKER_INIT__;",
    "/*__YAVIN_PLATFORM__*/",
    "/*__YAVIN_WEB__*/",
    "  return [init, shared, web, intl];",
    "})();",
  ].join("\n"),
};
const read =
  (changed = {}) =>
  (name) =>
    ({ ...files, ...changed })[name];

test("HOST-11 the host's scripts are checked as the host assembles them: names from other files are defined", () => {
  assert.deepEqual(check(assemble(read())), []);
});

test("HOST-11 a name nothing defines is reported at the file and line it is written", () => {
  const problems = check(
    assemble(read({ "vscode.js": "  const vscode = intl;\n  vsocde.x = 1;" })),
  );
  assert.equal(problems.length, 1);
  assert.deepEqual([problems[0].file, problems[0].line], ["vscode.js", 2]);
  assert.match(problems[0].message, /vsocde/);
});

test("HOST-11 a worker has no vscode.js: a name from it is undefined there", () => {
  const worker = files["worker.js"].replace("web, intl]", "web, intl, vscode]");
  const problems = check(assemble(read({ "worker.js": worker })));
  assert.deepEqual(
    problems.map((one) => [one.file, one.line]),
    [["worker.js", 5]],
  );
});

test("HOST-11 a syntax error and a missing splice mark are both failures", () => {
  assert.ok(check(assemble(read({ "intl.js": "  const intl = ;" }))).length > 0);
  assert.throws(() => assemble(read({ "worker.js": "(() => {})();" })), /__YAVIN_PLATFORM__/);
});
