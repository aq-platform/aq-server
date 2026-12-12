//! Generates `DOCKER_LOCAL_PROFILES` from the vendored harness catalog
//! (spec 0022 §1), plus the previous Codex recipe pins for gradual node rollout.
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
<<<<<<< HEAD
            "    DockerLocalProfile {{ harness: {:?}, cli_version: {:?}, adapter: {:?}, profile: {:?}, recipe_id: {:?}, recipe_digest: Some({:?}), bundle_recipe_version: {:?}, bundle_recipe_digest: {:?} }},",
            h.name, h.cli_version, h.adapter_id, h.result_profile, h.recipe.id, h.recipe.digest, h.bundle_recipe.version, h.bundle_recipe.digest
=======
            "    DockerLocalProfile {{ harness: {:?}, cli_version: {:?}, adapter: {:?}, profile: {:?}, recipe_id: {:?}, recipe_digest: Some({:?}), bundle_recipe: ({:?}, {:?}, {:?}) }},",
            h.name, h.cli_version, h.adapter_id, h.result_profile, h.recipe.id, h.recipe.digest,
            h.bundle_recipe.id, h.bundle_recipe.version, h.bundle_recipe.digest
>>>>>>> refs/remotes/central/main
        )
        .unwrap();
    }
    // Keep both previous recipe modes during the gradual node rollout.
    let codex = catalog.harness("codex").expect("catalog Codex");
    writeln!(out,
        "    DockerLocalProfile {{ harness: {:?}, cli_version: {:?}, adapter: {:?}, profile: {:?}, recipe_id: {:?}, recipe_digest: Some({:?}), bundle_recipe: ({:?}, {:?}, {:?}) }},",
        codex.name, "0.166.0", codex.adapter_id, codex.result_profile, codex.recipe.id,
        "453e000ecaa7f18d8c575fe37e03e2bcb875e45e94abcd4b55f789478111bbd9",
        codex.bundle_recipe.id, "2", "5cdcd45db9c1859d206cae3499f8ac244f88b639fb2cf1768e3809dcb3f6fae8"
    ).unwrap();
    out.push_str("];\n");
    let path = std::path::Path::new(&std::env::var_os("OUT_DIR").unwrap())
        .join("docker_local_profiles.rs");
    std::fs::write(path, out).expect("write generated docker-local profiles");
}
