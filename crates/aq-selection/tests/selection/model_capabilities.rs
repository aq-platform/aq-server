use super::*;
use aq_selection::harness_catalog::BundleInventory;

fn codex() -> (Fx, SelectionInputs) {
    let (mut fx, mut input) = fixture();
    let catalog = aq_harness_catalog::catalog().harness("codex").unwrap();
    let h = &mut input.node.harnesses[0];
    h.adapter.id = Text::new(&catalog.adapter_id).unwrap();
    h.cli_version = catalog.cli_version.clone();
    h.bundle = Some(BundleInventory {
        installed: true,
        version: catalog.cli_version.clone(),
        bundle_digest: Some(catalog.bundle.archive_sha256.clone()),
        runnable_models: None,
        unsupported_models: Some(vec![]),
    });
    fx.intelligence.candidates[0].model = "gpt-6.3-astra".into();
    input.observations[0].scope.model = Some("gpt-6.3-astra".into());
    (fx, input)
}
fn refuses(fx: &Fx, input: &SelectionInputs, reason: &str) {
    let out = select(fx, input).unwrap();
    assert_eq!(out.resolved.unwrap().choice.model, "model-b");
    assert!(
        out.traces
            .iter()
            .any(|t| t.state == CandidateState::Unsupported
                && t.reason_codes.contains(&reason.into())),
        "{:?}",
        out.traces
    );
}

#[test]
fn exhaustive_model_list_including_empty_and_provider_selected_denials() {
    let (fx, mut input) = codex();
    assert_eq!(
        select(&fx, &input).unwrap().resolved.unwrap().choice.model,
        "gpt-6.3-astra"
    );
    for models in [vec![], vec!["other-model".into()]] {
        input.node.harnesses[0]
            .bundle
            .as_mut()
            .unwrap()
            .runnable_models = Some(models);
        refuses(&fx, &input, "harness_model_unsupported");
    }
    let bundle = input.node.harnesses[0].bundle.as_mut().unwrap();
    bundle.runnable_models = Some(vec!["gpt-6.3-astra".into()]);
    assert_eq!(
        select(&fx, &input).unwrap().resolved.unwrap().choice.model,
        "gpt-6.3-astra"
    );
    let bundle = input.node.harnesses[0].bundle.as_mut().unwrap();
    bundle.unsupported_models = Some(vec!["gpt-6.3-astra".into()]);
    refuses(&fx, &input, "harness_model_unsupported");
    let bundle = input.node.harnesses[0].bundle.as_mut().unwrap();
    bundle.runnable_models = None;
    refuses(&fx, &input, "harness_model_unsupported");
}

#[test]
fn legacy_capabilities_are_unknown_for_models_with_catalog_floors() {
    let (mut fx, mut input) = codex();
    input.node.harnesses[0]
        .bundle
        .as_mut()
        .unwrap()
        .unsupported_models = None;
    refuses(&fx, &input, "harness_model_capability_unknown");
    fx.intelligence.candidates[0].model = "model-a".into();
    input.observations[0].scope.model = Some("model-a".into());
    assert_eq!(
        select(&fx, &input).unwrap().resolved.unwrap().choice.model,
        "model-a"
    );
}

#[test]
fn uninstalled_missing_and_digest_mismatched_bundles_are_skipped() {
    let (fx, input) = codex();
    for kind in 0..4 {
        let mut changed = input.clone();
        let h = &mut changed.node.harnesses[0];
        match kind {
            0 => h.bundle = None,
            1 => h.bundle.as_mut().unwrap().installed = false,
            2 => h.bundle.as_mut().unwrap().bundle_digest = None,
            _ => h.bundle.as_mut().unwrap().bundle_digest = Some("f".repeat(64)),
        }
        refuses(&fx, &changed, "harness_bundle_unavailable");
    }
}

#[test]
fn verified_archive_allows_label_drift_but_preserves_model_floors() {
    let (mut fx, mut input) = codex();
    input.node.harnesses[0].bundle.as_mut().unwrap().version = "0.166.0".into();
    refuses(&fx, &input, "harness_model_unsupported");
    fx.intelligence.candidates[0].model = "model-a".into();
    input.observations[0].scope.model = Some("model-a".into());
    assert_eq!(
        select(&fx, &input).unwrap().resolved.unwrap().choice.model,
        "model-a"
    );
    input.node.harnesses[0]
        .bundle
        .as_mut()
        .unwrap()
        .bundle_digest = Some("f".repeat(64));
    refuses(&fx, &input, "harness_bundle_unavailable");
}

#[test]
fn astra_floor_is_read_from_the_catalog_even_with_a_positive_node_claim() {
    let catalog = aq_harness_catalog::catalog().harness("codex").unwrap();
    let floor = &catalog.model_constraints.minimum_cli_versions["gpt-6.3-astra"];
    assert!(!catalog.supports_model("0.166.0", "gpt-6.3-astra"));
    assert!(catalog.supports_model(floor, "gpt-6.3-astra"));
    let (fx, mut input) = codex();
    input.node.harnesses[0].cli_version = "0.166.0".into();
    let bundle = input.node.harnesses[0].bundle.as_mut().unwrap();
    bundle.version = "0.166.0".into();
    bundle.runnable_models = Some(vec!["gpt-6.3-astra".into()]);
    refuses(&fx, &input, "harness_model_unsupported");
    // Alternate native adapters cannot bypass the catalog's model floor.
    input.node.harnesses[0].adapter.id = Text::new("aq.codex-result-local-adapter").unwrap();
    input.node.harnesses[0].bundle = None;
    refuses(&fx, &input, "harness_model_unsupported");
    input.node.harnesses[0].cli_version = floor.clone();
    refuses(&fx, &input, "harness_model_capability_unknown");
}
