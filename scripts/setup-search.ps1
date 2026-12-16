# Fetches the bundled ripgrep. Kept as an entry point because CI, the nightly workflow and
# RELEASE.md call it by this name; the work, and the pinned version and checksum, live in
# scripts/setup.mjs so that there is exactly one of each (REL-1).
#
# Nothing is pinned in this file on purpose. Two copies of a checksum drift, and the one that
# drifts is the one nobody is looking at -- `setup.test.mjs` fails if a pin appears here.
$ErrorActionPreference = 'Stop'
node (Join-Path $PSScriptRoot 'setup.mjs') --search-only
if ($LASTEXITCODE -ne 0) { throw "setup.mjs --search-only failed with exit code $LASTEXITCODE" }
