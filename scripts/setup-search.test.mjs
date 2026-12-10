// What `scripts/setup-search.ps1` promises about the binary it fetches (REL-1).
//
// The script itself is PowerShell and downloads from the network, so what is checked here is its
// text: that the checksum it compares against is the one pinned in this repository, and that the
// pin, the recorded VERSION.txt and the version it fetches all say the same thing. A checksum
// fetched from the same release as the archive proves nothing -- a replaced asset brings its own
// matching checksum with it -- which is exactly the mistake these tests are here to catch.

import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const script = readFileSync(new URL("./setup-search.ps1", import.meta.url), "utf8");
const recorded = readFileSync(
  fileURLToPath(new URL("../src-tauri/resources/search/VERSION.txt", import.meta.url)),
  "utf8",
);

const assignments = (name) => [
  ...script.matchAll(new RegExp(`^\\s*\\$${name}\\s*=\\s*(.*)$`, "gm")),
];

test("the checksum compared against is the pinned one, assigned once and never downloaded", () => {
  const pins = assignments("expected");
  assert.equal(
    pins.length,
    1,
    `$expected is assigned ${pins.length} times; it must be pinned once`,
  );
  assert.match(pins[0][1], /^'[0-9a-f]{64}'/, "the pin is a literal SHA-256 in this file");
  assert.ok(
    !/\$expected\s*=\s*.*(Invoke-WebRequest|\$checksum)/.test(script),
    "a checksum from the network never replaces the pin",
  );
  // And the comparison is against it.
  assert.match(script, /Get-FileHash[^\n]*-ne \$expected/);
});

test("the pin, the version fetched and what VERSION.txt records are the same", () => {
  const pin = assignments("expected")[0][1].match(/[0-9a-f]{64}/)[0];
  const version = assignments("version")[0][1].match(/'([^']+)'/)[1];
  assert.match(recorded, new RegExp(`^${version}\\n`), "VERSION.txt names the version fetched");
  assert.ok(recorded.includes(pin), "VERSION.txt records the pinned checksum");
  assert.ok(recorded.includes(`/${version}/`), "and the release it came from");
});
