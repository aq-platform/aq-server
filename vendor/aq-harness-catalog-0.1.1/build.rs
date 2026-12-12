use std::{env, fs, path::PathBuf};
<<<<<<< HEAD:vendor/aq-harness-catalog-0.1.1/build.rs
=======

>>>>>>> refs/remotes/central/main:vendor/aq-harness-catalog-0.1.0/build.rs
fn main() {
    println!("cargo:rerun-if-changed=harness-catalog.json");
    let catalog: serde_json::Value =
        serde_json::from_str(&fs::read_to_string("harness-catalog.json").unwrap()).unwrap();
<<<<<<< HEAD:vendor/aq-harness-catalog-0.1.1/build.rs
    let mut constants = String::new();
    for harness in catalog["harnesses"].as_array().unwrap() {
        let name = harness["name"].as_str().unwrap().to_uppercase();
        let version = harness["cli_version"].as_str().unwrap();
        constants.push_str(&format!(
            "pub const {name}_CLI_VERSION: &str = {version:?};\n"
        ));
    }
    let antigravity = catalog["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == "antigravity")
        .unwrap();
    let parser = antigravity["observations"][0]["parser"]["id"]
        .as_str()
        .unwrap();
    constants.push_str(&format!(
        "pub const ANTIGRAVITY_PARSER_ID: &str = {parser:?};\n"
    ));
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("codex_version.rs"),
        constants,
=======
    let codex = catalog["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == "codex")
        .expect("catalog contains Codex");
    let version = codex["cli_version"].as_str().unwrap();
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("codex_version.rs"),
        format!("pub const CODEX_CLI_VERSION: &str = {version:?};\n"),
>>>>>>> refs/remotes/central/main:vendor/aq-harness-catalog-0.1.0/build.rs
    )
    .unwrap();
}
