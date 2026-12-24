//! The docker-local sandbox executors: a harness the node always runs inside a
//! node-owned container, driven without terminal input in the long phase. One
//! table names each exact adapter, result profile and recipe, so manifest
//! admission and the server's result startup cannot disagree. `build.rs`
//! generates the table from the vendored harness catalog (spec 0022 §1), in
//! catalog order: Claude, Codex, OpenCode, Antigravity.

/// One docker-local executor. Matching is by exact value, never by prefix.
pub struct DockerLocalProfile {
    pub harness: &'static str,
    pub cli_version: &'static str,
    /// The result adapter's artifact id (not the interactive Codex adapter).
    pub adapter: &'static str,
    /// The result-local profile its adapter definition names.
    pub profile: &'static str,
    pub recipe_id: &'static str,
    /// Exact recipe digest. `None` pins the recipe by id and version only.
    pub recipe_digest: Option<&'static str>,
    /// Exact bundle recipe (id, version, digest).
    pub bundle_recipe: (&'static str, &'static str, &'static str),
    /// Additional native TUI recipe. Requires the same installed bundle and exact opt-in.
    pub native_terminal_recipe: Option<(&'static str, &'static str, &'static str)>,
}

include!(concat!(env!("OUT_DIR"), "/docker_local_profiles.rs"));

#[cfg(test)]
mod tests {
    use super::DOCKER_LOCAL_PROFILES;
    use crate::Digest;

    /// The compiled pins equal the vendored catalog, row for row: a catalog
    /// change that the generated table does not carry fails here.
    #[test]
    fn docker_local_profiles_pin_the_catalog_recipes() {
        let catalog = aq_harness_catalog::catalog();
        assert_eq!(DOCKER_LOCAL_PROFILES.len(), catalog.harnesses.len());
        for (pin, h) in DOCKER_LOCAL_PROFILES.iter().zip(&catalog.harnesses) {
            assert_eq!(
                (pin.harness, pin.cli_version, pin.adapter, pin.profile),
                (
                    h.name.as_str(),
                    h.cli_version.as_str(),
                    h.adapter_id.as_str(),
                    h.result_profile.as_str()
                )
            );
            assert_eq!(pin.recipe_id, h.recipe.id);
            assert_eq!(
                pin.native_terminal_recipe,
                h.native_terminal_recipe.as_ref().map(|r| (
                    r.id.as_str(),
                    r.version.as_str(),
                    r.digest.as_str()
                ))
            );
            assert_eq!(
                pin.recipe_digest,
                Some(h.recipe.digest.as_str()),
                "{}",
                h.name
            );
            assert_eq!(
                pin.bundle_recipe,
                (
                    h.bundle_recipe.id.as_str(),
                    h.bundle_recipe.version.as_str(),
                    h.bundle_recipe.digest.as_str()
                )
            );
        }
        let names: Vec<_> = DOCKER_LOCAL_PROFILES.iter().map(|p| p.harness).collect();
        assert_eq!(names, ["claude", "codex", "opencode", "antigravity"]);
    }

    /// The vendored copy is the reviewed upstream source: an edit of the
    /// catalog (a recipe digest, a version) without a new source pin fails here.
    #[test]
    fn vendored_catalog_matches_its_source_pin() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../vendor/");
        let pin: serde_json::Value = serde_json::from_slice(
            &std::fs::read(format!("{root}aq-harness-catalog-0.1.6-source.json")).unwrap(),
        )
        .unwrap();
        let vendored = pin["vendor_root"].as_str().unwrap();
        assert_eq!(vendored, "vendor/aq-harness-catalog-0.1.6");
        let files = pin["files"].as_array().unwrap();
        assert!(files.iter().any(|f| f["path"] == "harness-catalog.json"));
        for file in files {
            let path = file["path"].as_str().unwrap();
            let bytes = std::fs::read(format!("{root}aq-harness-catalog-0.1.6/{path}")).unwrap();
            assert_eq!(
                bytes.len() as u64,
                file["bytes"].as_u64().unwrap(),
                "{path}"
            );
            let digest = Digest::of(&bytes);
            assert_eq!(digest.as_str(), file["sha256"].as_str().unwrap(), "{path}");
        }
        let catalog_json = std::fs::read_to_string(format!(
            "{root}aq-harness-catalog-0.1.6/harness-catalog.json"
        ))
        .unwrap();
        assert_eq!(catalog_json, aq_harness_catalog::CATALOG_JSON);
    }
    #[test]
    fn rollout_publications_match_their_release_manifests() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor");
        for (package, retained_source) in [
            ("aq-admission-0.3.4", true),
            ("aq-admission-0.3.6", false),
            ("aq-admission-0.3.7", false),
            ("aq-admission-0.3.8", false),
            ("aq-admission-0.3.11", false),
            ("aq-harness-catalog-0.1.0", false),
            ("aq-harness-catalog-0.1.2", true),
            ("aq-harness-catalog-0.1.3", true),
            ("aq-harness-catalog-0.1.6", true),
        ] {
            let manifest: serde_json::Value = serde_json::from_slice(
                &std::fs::read(root.join(format!("{package}.json"))).unwrap(),
            )
            .unwrap();
            let archive = std::fs::read(root.join(format!("{package}.tar.gz"))).unwrap();
            assert_eq!(
                Digest::of(&archive).as_str(),
                manifest["sha256"].as_str().unwrap()
            );
            if retained_source {
                for (path, expected) in manifest["files"].as_object().unwrap() {
                    let bytes = std::fs::read(root.join(package).join(path)).unwrap();
                    assert_eq!(
                        Digest::of(&bytes).as_str(),
                        expected.as_str().unwrap(),
                        "{package}/{path}"
                    );
                }
            }
        }
        let current: serde_json::Value =
            serde_json::from_str(include_str!("../../../vendor/admission-contract.json")).unwrap();
        let archive = std::fs::read(
            root.parent()
                .unwrap()
                .join(current["archive"].as_str().unwrap()),
        )
        .unwrap();
        assert_eq!(
            Digest::of(&archive).as_str(),
            current["archive_sha256"].as_str().unwrap()
        );
        for (path, expected) in current["files"].as_object().unwrap() {
            let bytes = std::fs::read(
                root.parent()
                    .unwrap()
                    .join(current["directory"].as_str().unwrap())
                    .join(path),
            )
            .unwrap();
            assert_eq!(
                Digest::of(&bytes).as_str(),
                expected.as_str().unwrap(),
                "{path}"
            );
        }
    }
    #[test]
    fn worker_definition_exports_match_both_catalog_recipe_modes() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../protocol/harness-catalog-rollout/v3");
        for (file, bundle) in [
            ("image-definitions.json", false),
            ("bundle-definitions.json", true),
        ] {
            let export: serde_json::Value =
                serde_json::from_slice(&std::fs::read(root.join(file)).unwrap()).unwrap();
            for h in &aq_harness_catalog::catalog().harnesses {
                let key = match h.name.as_str() {
                    "claude" => "recipe".to_owned(),
                    name => format!("{name}_recipe"),
                };
                let recipe = &export[key];
                let expected = if bundle { &h.bundle_recipe } else { &h.recipe };
                assert_eq!(recipe["id"], expected.id);
                assert_eq!(recipe["version"], expected.version);
                assert_eq!(recipe["digest"], expected.digest);
                assert_eq!(
                    Digest::of(recipe["body"].as_str().unwrap().as_bytes()).as_str(),
                    expected.digest
                );
                let body: serde_json::Value =
                    serde_json::from_str(recipe["body"].as_str().unwrap()).unwrap();
                assert_eq!(body["cli_version"], h.cli_version);
                assert_eq!(body["profile"], h.result_profile);
            }
        }
    }
}
