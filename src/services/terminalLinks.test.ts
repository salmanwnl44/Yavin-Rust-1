import assert from "node:assert/strict";
import test from "node:test";
import {
  classifyTerminalLink,
  confirmationPrompt,
  isOpenable,
  needsConfirmation,
  OPENABLE_LINK,
} from "./terminalLinks.ts";

/**
 * The table this file shares with `src-tauri/src/external.rs`'s `TABLE` (TERM-8.1).
 *
 * The two classifiers are deliberately separate -- native decides what may be handed to the OS
 * launcher, the frontend decides what to underline and what to ask about -- and this table is
 * the only thing keeping them in step. The URLs and the expected kinds are the same on both
 * sides, in the same order, so a diff of one is readable against the other. Change the rule,
 * change both tables.
 */
const TABLE: readonly (readonly [string, string])[] = [
  // Loopback: this machine, opened without asking.
  ["http://localhost:5173/", "loopback"],
  ["http://127.0.0.1:8080", "loopback"],
  ["http://127.1.2.3:8080", "loopback"],
  ["http://[::1]:3000/path", "loopback"],
  ["http://0.0.0.0:8000", "loopback"],
  // Not loopback: the host is a different host that merely starts the same way.
  ["http://localhost.evil.test", "unencrypted"],
  ["http://127.0.0.1.evil.test", "unencrypted"],
  // A private network: somebody's own, but not this machine.
  ["http://192.168.1.20:5173", "private"],
  ["http://10.0.0.5/app", "private"],
  ["http://172.16.0.1", "private"],
  ["http://172.31.255.254", "private"],
  ["http://169.254.1.1", "private"],
  ["http://printer.local", "private"],
  ["http://Printer.LOCAL/status", "private"],
  ["http://[fd00::1]:8080", "private"],
  ["http://[fe80::1]/", "private"],
  // 172.15 and 172.32 are outside RFC 1918's 172.16/12.
  ["http://172.15.0.1", "unencrypted"],
  ["http://172.32.0.1", "unencrypted"],
  // Any other plain-http host.
  ["http://example.com", "unencrypted"],
  ["http://example.com:8080/a?b=1#c", "unencrypted"],
  // https, to anywhere.
  ["https://github.com/owner/repo", "secure"],
  ["https://192.168.1.20/", "secure"],
  ["https://localhost:5173/", "secure"],
  // Refused, whatever the user agrees to.
  ["file:///C:/Windows/System32/cmd.exe", "refused"],
  ["javascript:alert(1)", "refused"],
  ["vscode://x", "refused"],
  ["mailto:someone@example.com", "refused"],
  ["//host/share", "refused"],
  ["\\\\host\\share\\x.exe", "refused"],
  ["http://", "refused"],
  ["", "refused"],
  // A comma would let `explorer.exe` open a second target.
  ["http://example.com/a,b", "refused"],
  ["https://example.com/a,\\\\host\\share", "refused"],
  // Whitespace, quotes, backslashes and pipes: no business in a web URL.
  ["http://example.com/a b", "refused"],
  ['http://example.com/a"b', "refused"],
  ["http://example.com/a|b", "refused"],
  ["http://-dash.example.com", "refused"],
];

test("TERM-8.1 a terminal link is classified by where it leads", () => {
  for (const [url, expected] of TABLE) {
    assert.equal(classifyTerminalLink(url).kind, expected, `classifying ${JSON.stringify(url)}`);
  }
});

test("TERM-8.1 an over-long URL is refused at the same cap as the native scanner", () => {
  assert.equal(classifyTerminalLink(`http://example.com/${"a".repeat(2048)}`).kind, "refused");
  // At the cap exactly: still a link.
  const atCap = `http://example.com/${"a".repeat(2048 - 19)}`;
  assert.equal(atCap.length, 2048);
  assert.equal(classifyTerminalLink(atCap).kind, "unencrypted");
});

test("TERM-8.1 a bind address is opened as localhost, because it is not a destination", () => {
  // `0.0.0.0` means "listening on every interface". Browsers differ on what they do with it,
  // and the one place it certainly reaches from here is `localhost`.
  const link = classifyTerminalLink("http://0.0.0.0:8000/app?x=1");
  assert.deepEqual(link, { kind: "loopback", url: "http://localhost:8000/app?x=1" });
  assert.equal(needsConfirmation(link), false);
  // Only the host is rewritten, not a later occurrence in the path.
  assert.equal(
    (classifyTerminalLink("http://0.0.0.0:8000/0.0.0.0") as { url: string }).url,
    "http://localhost:8000/0.0.0.0",
  );
});

test("TERM-8.1 what needs confirming is what could be somebody else's machine", () => {
  for (const asked of ["http://192.168.1.20:5173", "http://printer.local", "http://example.com"]) {
    assert.equal(needsConfirmation(classifyTerminalLink(asked)), true, `should ask: ${asked}`);
  }
  for (const silent of ["http://localhost:5173/", "http://0.0.0.0:8000", "https://github.com/x"]) {
    assert.equal(
      needsConfirmation(classifyTerminalLink(silent)),
      false,
      `should not ask: ${silent}`,
    );
  }
  assert.equal(needsConfirmation({ kind: "refused" }), false);
});

test("TERM-8.1 a URL the classifier refuses is reported as not worth underlining", () => {
  // Underlining what cannot be opened is the whole complaint behind this issue: the user got a
  // link they could see, could not open, and was given no reason they could act on.
  for (const [url, expected] of TABLE) {
    assert.equal(isOpenable(url), expected !== "refused", `underline ${JSON.stringify(url)}?`);
  }
});

test("TERM-8.1 the addon's pattern underlines exactly what the launcher would accept", () => {
  // `WebLinksAddon` takes a pattern, not a validator, so the pattern is the only way to stop a
  // refused URL being underlined. What matters is the direction of any discrepancy: the pattern
  // may underline *less* than the classifier accepts, never more -- underlining something the
  // click then refuses is the complaint this issue is about.
  for (const [url, expected] of TABLE) {
    const match = OPENABLE_LINK.exec(url);
    const whole = match?.[0] === url;
    if (expected === "refused") {
      assert.equal(whole, false, `must not underline whole: ${JSON.stringify(url)}`);
    } else {
      assert.equal(whole, true, `must underline whole: ${JSON.stringify(url)}`);
    }
  }
});

test("TERM-8.1 the pattern stops at a comma and before an over-long URL ends", () => {
  // A comma is not part of a URL, and it is a comma that would let `explorer` open a second
  // target -- so the underline stops there, on the part that is a URL.
  assert.equal(OPENABLE_LINK.exec("http://example.com/a,b")?.[0], "http://example.com/a");

  // The cap cannot be expressed exactly for both schemes in one pattern (they differ in length),
  // so it is set one character short: an over-long URL is underlined only in part, and the click
  // refuses it. Short of the cap is where the pattern and the classifier must agree.
  const long = `http://example.com/${"a".repeat(2048)}`;
  const matched = OPENABLE_LINK.exec(long)?.[0] ?? "";
  assert.ok(matched.length < long.length, "an over-long URL is not underlined whole");
  assert.ok(matched.length <= 2048, "and what is underlined is never over the cap");
});

test("TERM-8.1 the prompt names the whole URL and says why to hesitate", () => {
  // The text a link is drawn over says nothing about where it leads -- an OSC 8 hyperlink can
  // label itself anything at all -- so the URL itself has to be in the question.
  const lan = confirmationPrompt(classifyTerminalLink("http://192.168.1.20:5173/admin"));
  assert.match(String(lan), /http:\/\/192\.168\.1\.20:5173\/admin/);
  assert.match(String(lan), /local network/);

  const plain = confirmationPrompt(classifyTerminalLink("http://example.com/login"));
  assert.match(String(plain), /http:\/\/example\.com\/login/);
  assert.match(String(plain), /not encrypted/);

  // Nothing is asked where nothing needs asking.
  assert.equal(confirmationPrompt(classifyTerminalLink("http://localhost:5173/")), null);
  assert.equal(confirmationPrompt(classifyTerminalLink("https://github.com/x")), null);
  assert.equal(confirmationPrompt({ kind: "refused" }), null);
});

test("TERM-8.1 the userinfo trick does not smuggle a host past the classification", () => {
  // `http://localhost@evil.test/` goes to `evil.test`; the host is what follows the last `@`.
  assert.equal(classifyTerminalLink("http://localhost@evil.test/").kind, "unencrypted");
  assert.equal(classifyTerminalLink("http://evil.test@127.0.0.1/").kind, "loopback");
  // A leading-zero octet is not an address this recognises, because a browser may read it as
  // octal and reach a different host than the one it appears to name.
  assert.equal(classifyTerminalLink("http://127.0.0.01/").kind, "unencrypted");
  assert.equal(classifyTerminalLink("http://192.168.01.1/").kind, "unencrypted");
});
