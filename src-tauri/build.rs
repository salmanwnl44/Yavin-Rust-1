// REL-3: a build script is its own target, so the crate root's deny does not reach it, and the
// `#[expect]` attributes below need the lint on to be fulfilled.
#![deny(clippy::unwrap_used, clippy::expect_used)]

fn main() {
    // Yavin's version has one source: `version` in tauri.conf.json, what the installer carries
    // (EXT-24). The crate's own version (Cargo.toml) is not the product's, so native code reads
    // the product version from here -- `env!("YAVIN_VERSION")` -- and never CARGO_PKG_VERSION.
    println!("cargo:rerun-if-changed=tauri.conf.json");
    // A build script has no caller to return an error to, and a build that cannot read or parse
    // the configuration it is built from must stop rather than guess. The panic is the report:
    // cargo prints the message and fails the build (REL-3).
    #[expect(
        clippy::expect_used,
        reason = "a build script's only way to fail is to panic; the message is the report"
    )]
    let conf = std::fs::read_to_string("tauri.conf.json").expect("tauri.conf.json is readable");
    #[expect(
        clippy::expect_used,
        reason = "as above: a build script reports by panicking"
    )]
    let conf: serde_json::Value = serde_json::from_str(&conf).expect("tauri.conf.json is JSON");
    #[expect(
        clippy::expect_used,
        reason = "as above: a build script reports by panicking"
    )]
    let version = conf["version"]
        .as_str()
        .expect("tauri.conf.json has a version");
    println!("cargo:rustc-env=YAVIN_VERSION={version}");

    // REL-1: the resources a bundle needs, checked here so that their absence says what to do.
    //
    // `tauri.conf.json`'s `bundle.resources` names `resources/search/rg.exe` and
    // `resources/extension-host/*`. Neither is in the repository, so on a clean clone the build
    // failed on a missing path with nothing to suggest -- and the two commands that produce them
    // were discoverable only by reading `scripts/`. There is one command now, and this is where
    // someone finds out about it.
    //
    // A warning rather than a hard failure: `cargo check` on the library alone is a reasonable
    // thing to do without the bundle's payload, and `tauri_build` below fails by itself when the
    // resources are genuinely required. What was missing was the sentence, not the failure.
    // The host is checked by its binary, not by its folder. `resources/extension-host/` is in
    // the repository -- it holds a README -- so a check on the folder passed on a clean clone
    // with no host built at all, which is exactly the case this warning exists for. The folder
    // existing is what made it look right while it said nothing.
    let host = if cfg!(windows) {
        "resources/extension-host/yavin-extension-host.exe"
    } else {
        "resources/extension-host/yavin-extension-host"
    };
    for (path, what) in [
        ("resources/search/rg.exe", "the search tool"),
        (host, "the extension host"),
    ] {
        if !std::path::Path::new(path).exists() {
            println!(
                "cargo:warning={path} is missing ({what}). Run `npm run setup` from the \
                 repository root; it fetches the pinned ripgrep and builds the host."
            );
        }
    }

    // Which flavour this build is, decided by the features cargo was actually given rather than by
    // a configuration file beside it: a test flavour accepts a loopback registry whose anchor comes
    // from the environment (`test-registry`) or registers a server profile from a test
    // (`c2-test-profiles`). Native code reads it as `env!("YAVIN_BUILD_FLAVOR")`; a window or About
    // line spelling it as `concat!("yavin-build-flavor=", env!("YAVIN_BUILD_FLAVOR"))` puts the
    // marker scripts/validate-artifact.mjs --binary looks for into the linked binary, so a release
    // is checked against what was linked and not against what a configuration claims.
    let test_flavor = std::env::var_os("CARGO_FEATURE_TEST_REGISTRY").is_some()
        || std::env::var_os("CARGO_FEATURE_C2_TEST_PROFILES").is_some();
    let flavor = if test_flavor { "test" } else { "production" };
    println!("cargo:rustc-env=YAVIN_BUILD_FLAVOR={flavor}");

    // A clone has neither the bundled search binary nor the extension host: both are fetched or
    // built by a script, and without them Tauri's own resource check fails with a path and
    // nothing else -- on the main crate only, after the others have checked fine, which reads
    // like a broken checkout rather than a missing step. Each one says what to run (REL-1).
    //
    // Only the search binary: `resources/extension-host/*` is a glob and the README beside the
    // host satisfies it, so a missing host does not fail the build -- shipping one that is only
    // that placeholder is what `scripts/validate-artifact.mjs` refuses.
    let search = "resources/search/rg.exe";
    println!("cargo:rerun-if-changed={search}");
    if !std::path::Path::new(search).exists() {
        panic!(
            "src-tauri/{search} is missing: the bundled search binary is not kept in the \
             repository. Run this once per checkout, from the repository root:\n\n    \
             powershell -File scripts/setup-search.ps1\n\nIt fetches ripgrep and checks it \
             against the checksum pinned in that script. The extension host, built by `node \
             scripts/build-extension-host.mjs`, is needed to run extensions but not to build.\n"
        );
    }

    // The day this was built, as days since 1970-01-01. Nothing was signed before a build
    // existed, so no clock that says it is earlier than this can be believed when a signature's
    // validity is being judged (`package_trust::today`).
    let built = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs() / 86_400)
        .unwrap_or(0);
    println!("cargo:rustc-env=YAVIN_BUILD_DAY={built}");

    // Every command the window may call is declared, so Tauri generates a permission for each
    // and the capability file decides which window holds them (SEC-04). Without a manifest
    // Tauri declares none, every registered command is callable from anywhere in the window,
    // and the capability file governs only Tauri's own core commands.
    println!("cargo:rerun-if-changed=src/commands.rs");
    let manifest = tauri_build::AppManifest::new().commands(COMMANDS);
    #[expect(
        clippy::expect_used,
        reason = "a disagreement between the manifest and the capabilities must fail the build"
    )]
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(manifest))
        .expect("the app manifest and the capability files agree")
}

// The one list, shared with `lib.rs`, which registers the same names.
include!("src/commands.rs");
