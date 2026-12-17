/**
 * Whether the editor's test hooks are installed: in development, and in a production bundle
 * built with `VITE_TEST_HOOKS=1` -- so the UI tests can also check the built application (its
 * workers, its chunks) -- never in the release build.
 *
 * `__TEST_HOOKS__` is defined by `vite.config.ts`, which explains there why this is a defined
 * global rather than a read of `import.meta.env`. In short: this is read at module scope, the
 * unit tests import these modules under plain `node --test` where `import.meta.env` is
 * `undefined`, and the `?.` that would fix that stops Vite replacing it -- which would leave
 * every hook block in the release bundle.
 *
 * The `typeof` guard is what makes it safe under Node, where the name is not declared at all.
 * Verified against real builds: zero occurrences of all seven hook names in a release build, one
 * or two each with `VITE_TEST_HOOKS=1`.
 */
declare const __TEST_HOOKS__: boolean;

export const TEST_HOOKS: boolean = typeof __TEST_HOOKS__ !== "undefined" && __TEST_HOOKS__;
