import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync, readdirSync } from "node:fs";
import { MAX_SEQUENCE, TerminalText } from "./terminalText.ts";

const lines = (...chunks: string[]) => {
  const text = new TerminalText();
  return [...chunks.flatMap((chunk) => text.push(chunk)), ...text.end()];
};
const E = "\u001b";

test("a move to another row ends the line, as a line break would (ConPTY places lines so)", () => {
  assert.deepEqual(lines(`first${E}[4;1Hsecond${E}[2Bthird${E}[Efourth${E}[7dfifth`), [
    "first",
    "second",
    "third",
    "fourth",
    "fifth",
  ]);
  // The column a move goes to is kept.
  assert.deepEqual(lines(`a${E}[2;5Hb`), ["a", "    b"]);
});

test("cursor-forward is spaces, erased characters are blanks, colours draw nothing", () => {
  assert.deepEqual(lines(`${E}[96msrc/a.ts${E}[m:${E}[93m2${E}[m${E}[3X${E}[3Cx`), [
    "src/a.ts:2   x",
  ]);
});

test("a lone carriage return redraws the line: what is written next replaces what was there", () => {
  // cargo's progress bar, erased and overwritten by the diagnostic.
  assert.deepEqual(
    lines(`    Building [   ] 0/1\r${E}[79X${E}[79C\rerror[E0425]: x\r\n --> a.rs:1:1\r\n`),
    ["error[E0425]: x", " --> a.rs:1:1"],
  );
  // Without erasing, what is not overwritten stays, as on screen.
  assert.deepEqual(lines("12345\rab\n"), ["ab345"]);
  // Erase to the end of the line.
  assert.deepEqual(lines(`12345\rab${E}[K\n`), ["ab"]);
});

test("clearing the screen ends the line; titles and progress (OSC) and modes draw nothing", () => {
  assert.deepEqual(
    lines(`${E}]0;C:\\cmd.exe\u0007${E}[?25lold${E}[2J${E}[3J${E}[Hnew${E}]9;4;1;0${E}\\!`),
    ["old", "new!"],
  );
});

test("a line is one line however wide: wrapping is the terminal's, not the stream's", () => {
  const long = "x".repeat(300);
  assert.deepEqual(lines(long + "\r\n"), [long]);
});

test("a sequence split across chunks reads the same as whole", () => {
  assert.deepEqual(lines("a", E, "[", "4;1", "Hb", `${E}]0;ti`, `tle${E}`, "\\c"), ["a", "bc"]);
});

test("every captured terminal output gives the same lines however it is chunked", () => {
  const dir = new URL("./fixtures/pty/", import.meta.url);
  const files = readdirSync(dir).filter((name) => name.endsWith(".pty"));
  assert.ok(files.length >= 8);
  for (const name of files) {
    const text = readFileSync(new URL(name, dir), "utf8");
    const whole = lines(text);
    assert.deepEqual(lines(...[...text]), whole, `${name}, one character at a time`);
    assert.deepEqual(lines(...(text.match(/[\s\S]{1,7}/g) ?? [])), whole, `${name}, 7 at a time`);
    for (const line of whole) assert.doesNotMatch(line, /\u001b/, `${name}: an escape was left`);
  }
});

test("an escape sequence that never ends costs one garbled line, not every line after it", () => {
  // A binary byte in a build log: `ESC ]` opens an OSC string and nothing in the rest of the
  // output ends it. Once it is too long to be a sequence, its introducer is dropped and what
  // follows is read as text.
  const junk = "j".repeat(MAX_SEQUENCE);
  const expected = [junk, "error[E0425]: x"];
  const stream = `${E}]${junk}\nerror[E0425]: x\n`;
  assert.deepEqual(lines(stream), expected);
  // However it is split, including a chunk that ends on the introducer itself.
  assert.deepEqual(lines(E, `]${junk}`, "\nerror[E0425]: x\n"), expected);
  assert.deepEqual(lines(...(stream.match(/[\s\S]{1,7}/g) ?? [])), expected);
  // A CSI whose parameters never end is bounded the same way.
  const params = ";".repeat(MAX_SEQUENCE);
  assert.deepEqual(lines(`${E}[${params}\nerror[E0425]: x\n`), [params, "error[E0425]: x"]);
});

test("a stray introducer holds a bounded amount and costs work in proportion to the output", () => {
  const text = new TerminalText();
  const chunk = "x".repeat(64 * 1024);
  const chunks = 32; // 2 MiB of output after the stray byte
  const tail = "\r\nerror[E0425]: x\r\n";
  const found: string[] = [];
  found.push(...text.push(`${E}]`)); // an OSC string that nothing ends
  for (let n = 0; n < chunks; n++) {
    found.push(...text.push(chunk));
    assert.ok(text.held() <= MAX_SEQUENCE, `${text.held()} characters held after chunk ${n}`);
  }
  found.push(...text.push(tail), ...text.end());
  // The diagnostics after the stray byte are still read...
  assert.ok(found.includes("error[E0425]: x"), `lines: ${JSON.stringify(found.slice(-2))}`);
  // ...and what was held was never scanned again from its start: the work stays in proportion
  // to the output, instead of growing with its square.
  const total = 2 + chunks * chunk.length + tail.length;
  assert.ok(
    text.handled() <= total + MAX_SEQUENCE * (chunks + 2),
    `${text.handled()} characters handled for ${total} of output`,
  );
});
