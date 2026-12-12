//! Generates `DOCKER_LOCAL_PROFILES` from the vendored harness catalog
//! (spec 0022 §1), plus the previous Codex image pin for gradual node rollout.
//! Every catalog harness is a docker-local executor.
use std::fmt::Write;

fn main() {
    // Rerun only when this script or the catalog build dependency changes.
    println!("cargo:rerun-if-changed=build.rs");
    let catalog = aq_harness_catalog::catalog();
    let mut out = String::new();
    writeln!(
        out,
        "pub const DOCKER_LOCAL_PROFILES: [DockerLocalProfile; {}] = [",
        catalog.harnesses.len() + 1
    )
    .unwrap();
    for h in &catalog.harnesses {
        writeln!(
            out,
            "    DockerLocalProfile {{ harness: {:?}, cli_version: {:?}, adapter: {:?}, profile: {:?}, recipe_id: {:?}, recipe_digest: Some({:?}) }},",
            h.name, h.cli_version, h.adapter_id, h.result_profile, h.recipe.id, h.recipe.digest
        )
        .unwrap();
    }
    // Keep the previous image recipe during the gradual node rollout.
    let codex = catalog.harness("codex").expect("catalog Codex");
    writeln!(out,
        "    DockerLocalProfile {{ harness: {:?}, cli_version: {:?}, adapter: {:?}, profile: {:?}, recipe_id: {:?}, recipe_digest: Some({:?}) }},",
        codex.name, "0.166.0", codex.adapter_id, codex.result_profile, codex.recipe.id,
        "453e000ecaa7f18d8c575fe37e03e2bcb875e45e94abcd4b55f789478111bbd9"
    ).unwrap();
    out.push_str("];\n");
    let path = std::path::Path::new(&std::env::var_os("OUT_DIR").unwrap())
        .join("docker_local_profiles.rs");
    std::fs::write(path, out).expect("write generated docker-local profiles");
}
