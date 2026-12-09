/**
 * A test's name, as the pattern a runner will match it by (SEC-14, LANG-10).
 *
 * Vitest, Jest and Playwright all read their name selector as a **regular expression**, while a
 * test's name is ordinary prose: `adds (1+1)`, `a[0] is empty`, `costs $1`. Passed through
 * unescaped, such a name is a pattern that means something else -- usually matching nothing, so
 * "run this test" runs none -- and in the worst case matching many tests. Escaped here, a name
 * stands for itself.
 */

/** Every character that means something in a JavaScript regular expression. */
const SPECIAL = /[.*+?^${}()|[\]\\]/g;

/** `name` as a pattern that matches that text and nothing else about it. */
export const literally = (name: string): string => name.replace(SPECIAL, "\\$&");

/**
 * `name` as a pattern that matches exactly it, end to end -- for Vitest and Jest, whose
 * `--testNamePattern` is matched against a test's whole name, so anchoring is what makes
 * "this one test" mean one test rather than every test whose name contains it.
 */
export const exactly = (name: string): string => `^${literally(name)}$`;
