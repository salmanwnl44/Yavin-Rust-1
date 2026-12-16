# Third-party notices

`THIRD_PARTY_NOTICES.txt` is generated into this folder, not kept in the repository. Build it with:

    node scripts/notices.mjs

It needs `cargo-about`, which CI installs in the two jobs that build an installer:

    cargo install cargo-about --locked --version 0.9.3 --features cli

`node scripts/notices.mjs --check` reports whether the file on disk matches what the two lockfiles
say it should be, without writing anything.

## Why this file is here

`bundle.resources` in `tauri.conf.json` names `resources/notices/*`, and `tauri_build` checks every
resource path at **build** time, not at bundle time. Naming the generated file directly would mean
`cargo check` fails in a fresh clone — and in every CI job that builds Rust — until somebody
installs `cargo-about` and runs the generator, which is a steep price for a file only the installer
needs.

A glob plus this README is the same arrangement `resources/extension-host/*` uses for the same
reason: the build is satisfied, and `scripts/validate-artifact.mjs` is what refuses to *ship* a
bundle whose notices file is missing, under 4 KB, or older than either lockfile. The check is where
it belongs, on the thing being released, rather than on everybody who compiles the project.
