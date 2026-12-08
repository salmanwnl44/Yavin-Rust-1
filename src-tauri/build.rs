fn main() {
    // Yavin's version has one source: `version` in tauri.conf.json, what the installer carries
    // (EXT-24). The crate's own version (Cargo.toml) is not the product's, so native code reads
    // the product version from here -- `env!("YAVIN_VERSION")` -- and never CARGO_PKG_VERSION.
    println!("cargo:rerun-if-changed=tauri.conf.json");
    let conf = std::fs::read_to_string("tauri.conf.json").expect("tauri.conf.json is readable");
    let conf: serde_json::Value = serde_json::from_str(&conf).expect("tauri.conf.json is JSON");
    let version = conf["version"]
        .as_str()
        .expect("tauri.conf.json has a version");
    println!("cargo:rustc-env=YAVIN_VERSION={version}");
    tauri_build::build()
}
