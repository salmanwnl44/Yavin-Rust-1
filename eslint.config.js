// The window's lint rules (REL-3).
//
// There was no JavaScript or TypeScript linter at all, and nine `eslint-disable-next-line`
// comments in `src/` that nothing read -- written by someone who expected a linter and left
// instructions for one that never arrived. Two rules is all nine of them name:
// `react-hooks/exhaustive-deps` (eight) and `no-control-regex` (one).
//
// So this config is deliberately narrow. It is not `recommended` over 230k lines of TypeScript,
// which would open with hundreds of findings nobody asked for and would have to be either fixed
// in one unreviewable change or switched off one rule at a time until it said nothing. It is the
// rules the code already asked for, enforced, plus the one that catches real bugs rather than
// style. Widening it is worth doing and belongs in its own change, where the findings can be read.
//
// `tsc` already covers types, and Prettier covers formatting, so neither is repeated here.

import tseslint from "typescript-eslint";
import reactHooks from "eslint-plugin-react-hooks";

export default tseslint.config(
  {
    // Everything that is not hand-written source: build output, dependencies, generated Rust
    // bindings, and the extension host's bundled JavaScript.
    ignores: [
      "dist/**",
      "node_modules/**",
      "src-tauri/**",
      "playwright-report/**",
      "test-results/**",
      "coverage/**",
    ],
  },
  {
    files: ["src/**/*.{ts,tsx}", "tests/**/*.ts", "scripts/**/*.mjs"],
    languageOptions: {
      parser: tseslint.parser,
      parserOptions: { ecmaFeatures: { jsx: true } },
    },
    plugins: { "react-hooks": reactHooks },
    linterOptions: {
      // The finding was "orphan `eslint-disable` comments": nine of them, suppressing rules that
      // no configured linter ran. Making an unused directive an error is what stops that
      // happening again -- a disable that suppresses nothing now fails the build instead of
      // sitting in the file for a year looking like it means something.
      reportUnusedDisableDirectives: "error",
    },
    rules: {
      // The one that catches bugs rather than style: a hook called conditionally, or inside a
      // loop or a callback, breaks React's state in ways that look like an unrelated fault.
      "react-hooks/rules-of-hooks": "error",
      // The eight disables name this one, and it reports 24 more. An effect whose dependency
      // list does not match what it reads is how a stale closure gets into the UI -- but adding
      // a dependency can also put a component into a render loop, so each of the 24 needs a
      // reading of what the effect does, not a bulk edit. A warning rather than an error, with
      // `--max-warnings` pinning the count so the number can fall and cannot rise.
      "react-hooks/exhaustive-deps": "warn",
      // `console` in the window, triaged (REL-3). The audit called 32 non-test calls
      // "untriaged", and the triage's answer is that there was nothing to clean up: every
      // `console.log` under `src/` is in a test file, and all but one of them is a benchmark
      // printing its own measurements. Non-test source uses `warn` (14), `error` (11) and
      // `debug` (1), and no `log` at all.
      //
      // So this is a ratchet rather than a cleanup. `log` is how a debugging print is spelled
      // and `warn`/`error`/`debug` are how a diagnostic is, and the rule now says so: it passes
      // today with nothing to fix, and the next stray `console.log` fails the build instead of
      // shipping.
      "no-console": ["error", { allow: ["warn", "error", "debug"] }],
      // `no-control-regex` is not configured, after measuring what it had to say: all 14 of its
      // findings are deliberate. A tab-name validator excluding `\u0000-\u001f`, an ANSI escape
      // stripper matching `\u001b[`, a path validator doing the same -- a control-character
      // class is precisely the right tool in each. The rule exists to catch a control character
      // that arrived in a pattern by accident, and none of these did, so it would have been 14
      // suppression comments for nothing. The one `eslint-disable no-control-regex` that was in
      // the tree is removed with it.
    },
  },
  {
    // Last on purpose. Flat config is ordered and a later entry wins for a file both match, so
    // this has to come after the block that sets the rule -- put first, it is simply overridden
    // and 49 findings come back (measured, after doing exactly that).
    //
    // A command-line tool's output *is* the console: `scripts/` holds the release gates, the
    // registry builder and the mutation runners, and 80 of the 111 `no-console` findings in the
    // tree are there. A test prints its measurements for the same reason -- a benchmark with
    // nothing to say is not a benchmark.
    files: ["scripts/**/*.mjs", "src/**/*.test.{ts,tsx}", "tests/**/*.ts"],
    rules: { "no-console": "off" },
  },
);
