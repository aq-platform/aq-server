//! Generates `DOCKER_LOCAL_PROFILES` from the vendored harness catalog
//! (spec 0022 §1), so no harness version, adapter, profile or recipe pin is
//! written in this crate. Every catalog harness is a docker-local executor.
use std::fmt::Write;

fn main() {
    // Rerun only when this script or the catalog build dependency changes.
    println!("cargo:rerun-if-changed=build.rs");
    let catalog = aq_harness_catalog::catalog();
    let mut out = String::new();
    writeln!(
        out,
        "pub const DOCKER_LOCAL_PROFILES: [DockerLocalProfile; {}] = [",
        catalog.harnesses.len()
    )
    .unwrap();
    for h in &catalog.harnesses {
        writeln!(
            out,
            "    DockerLocalProfile {{ harness: {:?}, cli_version: {:?}, adapter: {:?}, profile: {:?}, recipe_id: {:?}, recipe_digest: Some({:?}), bundle_recipe_version: {:?}, bundle_recipe_digest: {:?} }},",
            h.name, h.cli_version, h.adapter_id, h.result_profile, h.recipe.id, h.recipe.digest, h.bundle_recipe.version, h.bundle_recipe.digest
        )
        .unwrap();
    }
    out.push_str("];\n");
    let path = std::path::Path::new(&std::env::var_os("OUT_DIR").unwrap())
        .join("docker_local_profiles.rs");
    std::fs::write(path, out).expect("write generated docker-local profiles");
}
