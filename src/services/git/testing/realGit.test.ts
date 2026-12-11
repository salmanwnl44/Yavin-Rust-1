import assert from "node:assert/strict";
import test from "node:test";
import { realRepo } from "./realGit.ts";

/**
 * The harness's own line-ending property. The suites that run as a matrix depend on it, and it is
 * the one thing about `core.autocrlf` that a test cannot see from its own assertions: that the
 * configuration under test is the fixture's own. A developer's global `core.autocrlf` used to
 * reach the fixtures, which is what `GIT_CONFIG_NOSYSTEM`/`GIT_CONFIG_GLOBAL` are set for, and a
 * matrix that read its configuration from the machine would prove nothing on either setting.
 */

test("each fixture's own configuration decides the conversion, not the machine's", () => {
  for (const autocrlf of [false, true]) {
    const repo = realRepo({ autocrlf });
    try {
      assert.equal(repo.git("config", "core.autocrlf").trim(), String(autocrlf));
      // Which file the value came from, so a global or system one taking effect is visible here
      // rather than as an unexplained failure in a suite.
      assert.match(
        repo.git("config", "--show-origin", "core.autocrlf").trim(),
        /^file:[^\t]*\.git[\\/]config\t/,
        "the setting must come from the fixture, not from the machine Git is running on",
      );
      assert.equal(repo.eol, autocrlf ? "\r\n" : "\n");
      assert.equal(repo.text("one\ntwo\n"), `one${repo.eol}two${repo.eol}`);
    } finally {
      repo.dispose();
    }
  }
});
