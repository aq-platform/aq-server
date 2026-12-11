//! Generates the harness constants of `harness_catalog` from the vendored
//! harness catalog (spec 0022 §1): per harness `<NAME>_VERSION` and
//! `<NAME>_ADAPTER`, and Antigravity's bundle pin and fixed model list.
use std::fmt::Write;

fn main() {
    // Rerun only when this script or the catalog build dependency changes.
    println!("cargo:rerun-if-changed=build.rs");
    let catalog = aq_harness_catalog::catalog();
    let mut out = String::new();
    let mut item = |name: String, value: &str| {
        writeln!(out, "pub const {name}: &str = {value:?};").unwrap();
    };
    for h in &catalog.harnesses {
        let upper = h.name.to_ascii_uppercase();
        item(format!("{upper}_VERSION"), &h.cli_version);
        item(format!("{upper}_ADAPTER"), &h.adapter_id);
    }
    let antigravity = catalog.harness("antigravity").expect("catalog antigravity");
    let bundle = &antigravity.bundle;
    item("ANTIGRAVITY_ARCHIVE_URL".into(), &bundle.url);
    item("ANTIGRAVITY_ARCHIVE_SHA256".into(), &bundle.archive_sha256);
    item("ANTIGRAVITY_ARCHIVE_MEMBER".into(), &bundle.member);
    item("ANTIGRAVITY_BINARY_SHA256".into(), &bundle.binary_sha256);
    let models = (antigravity.model_constraints.allowed_models.as_ref())
        .expect("antigravity has a fixed model list");
    writeln!(
        out,
        "pub const ANTIGRAVITY_MODELS: [&str; {}] = {models:?};",
        models.len()
    )
    .unwrap();
    let path =
        std::path::Path::new(&std::env::var_os("OUT_DIR").unwrap()).join("harness_catalog_pins.rs");
    std::fs::write(path, out).expect("write generated harness catalog pins");
}
