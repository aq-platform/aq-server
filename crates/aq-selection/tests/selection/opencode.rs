use super::*;
use aq_selection::harness_catalog::*;

fn qualified() -> InstalledHarness {
    let mut h = installed("opencode");
    h.cli_version = OPENCODE_VERSION.into();
    h.adapter.id = Text::new(OPENCODE_ADAPTER).unwrap();
    h.capabilities.push(aq_session_protocol::Capability {
        id: Text::new("aq.harness.container-confinement").unwrap(),
        version: 1,
    });
    let catalog = aq_harness_catalog::catalog().harness("opencode").unwrap();
    h.bundle = Some(BundleInventory {
        installed: true,
        version: catalog.cli_version.clone(),
        bundle_digest: Some(catalog.bundle.archive_sha256.clone()),
        runnable_models: catalog.runnable_models(&catalog.cli_version),
        unsupported_models: Some(catalog.unsupported_models(&catalog.cli_version)),
    });
    h
}

#[test]
fn catalog_refuses_unknown_versions_adapters_and_missing_confinement() {
    let mut h = qualified();
    assert_eq!(validate_opencode(&h), Ok(()));
    for version in ["1.18.34", "1.18.36"] {
        h.cli_version = version.into();
        assert_eq!(validate_opencode(&h), Ok(()));
    }
    for version in ["", "unknown", "1.*.0", "1.2", "latest"] {
        h.cli_version = version.into();
        assert_eq!(
            validate_opencode(&h),
            Err(HarnessCatalogError::VersionUnqualified)
        );
    }
    h = qualified();
    h.adapter = artifact("unknown-adapter");
    assert_eq!(
        validate_opencode(&h),
        Err(HarnessCatalogError::AdapterUnqualified)
    );
    h = qualified();
    h.capabilities.clear();
    assert_eq!(
        validate_opencode(&h),
        Err(HarnessCatalogError::ContainerNotAdvertised)
    );
}

#[test]
fn subscription_responses_proxy_and_ollama_routes_are_explicit() {
    for (provider, kind, expected, wire) in [
        (
            "openai",
            CredentialKind::SubscriptionLogin,
            OpenCodeRoute::Subscription,
            "subscription",
        ),
        (
            "openai",
            CredentialKind::ApiKey,
            OpenCodeRoute::ResponsesProxy,
            "responses-proxy",
        ),
        (
            "ollama",
            CredentialKind::ApiKey,
            OpenCodeRoute::Ollama,
            "ollama",
        ),
    ] {
        let route = OpenCodeRoute::resolve(provider, kind).unwrap();
        assert_eq!(route, expected);
        assert_eq!(route.provider(), provider);
        assert_eq!(serde_json::to_value(route).unwrap(), wire);
    }
    for (provider, kind) in [
        ("google", CredentialKind::ApiKey),
        ("ollama", CredentialKind::SubscriptionLogin),
    ] {
        assert_eq!(
            OpenCodeRoute::resolve(provider, kind),
            Err(HarnessCatalogError::RouteUnqualified)
        );
    }
}

#[test]
fn owner_route_selects_only_the_qualified_advertised_container() {
    let (mut fx, mut input) = fixture();
    fx.intelligence.candidates[0].harnesses = vec!["opencode".into()];
    fx.intelligence.candidates[0].provider = "openai".into();
    fx.execution.harnesses = vec!["opencode".into()];
    fx.execution
        .credentials
        .insert("opencode".into(), "account-a".into());
    let fx = change_confinement(&fx, Confinement::ContainerPermitted, &mut input);
    input.credentials[0].provider = "openai".into();
    input.observations[0].scope.provider = "openai".into();
    input.node.harnesses = vec![qualified()];
    input.launches = vec![prepared("opencode")];
    let mut placement = super::placement::sandbox_placement(&input, OPENCODE_VERSION);
    placement.templates[0].harnesses = vec![AdvertisedHarness {
        harness: "opencode".into(),
        version: OPENCODE_VERSION.into(),
    }];
    placement.backend = Some(BackendKind::DockerLocal);
    input.placement = Some(placement);
    let route = aq_routing::Route {
        harnesses: vec!["opencode".into()],
        providers: vec!["openai".into()],
        ..serde_json::from_value(serde_json::json!({
            "class":"standard-high", "harnesses":[], "providers":[], "prefer":[],
            "lane":null, "provider_intent":"any", "reasons":[], "classification":null,
            "policy_digest":null, "structure_revision":null, "source":"owner", "ended_attempts":0,
            "judgment":null, "environment":null
        }))
        .unwrap()
    };
    input.route = Some(route.compact(1).unwrap().limits());
    let choice = select(&fx, &input).unwrap().resolved.unwrap().choice;
    assert_eq!(
        (&*choice.harness, &*choice.provider, &*choice.cli_version),
        ("opencode", "openai", OPENCODE_VERSION)
    );
    assert_eq!(recheck(input.placement.as_ref().unwrap(), &choice), Ok(()));
    let mut drift = input.clone();
    drift.node.harnesses[0].cli_version = "1.18.34".into();
    drift.placement.as_mut().unwrap().templates[0].harnesses[0].version = "1.18.34".into();
    let actual = select(&fx, &drift).unwrap().resolved.unwrap().choice;
    assert_eq!(actual.cli_version, "1.18.34");
    assert_eq!(recheck(drift.placement.as_ref().unwrap(), &actual), Ok(()));
    // A conflicting template still cannot supply the advertised release.
    for version in ["1.18.34", "unknown"] {
        let mut changed = input.clone();
        changed.node.harnesses[0].cli_version = version.into();
        assert!(select(&fx, &changed).unwrap().resolved.is_none());
    }
    let mut absent = input.clone();
    absent.placement = None;
    assert!(select(&fx, &absent).unwrap().resolved.is_none());
    let mut wrong = input.clone();
    wrong.placement.as_mut().unwrap().templates[0].harnesses[0].version = "1.18.34".into();
    assert!(select(&fx, &wrong).unwrap().resolved.is_none());
    assert_eq!(
        recheck(wrong.placement.as_ref().unwrap(), &choice),
        Err("template_missing_selected_harness_version")
    );
    for confinement in [Confinement::Native, Confinement::NativeRequired] {
        let denied = change_confinement(&fx, confinement, &mut input);
        assert!(select(&denied, &input).unwrap().resolved.is_none());
    }
    input.node.harnesses[0].capabilities.clear();
    assert!(select(&fx, &input).unwrap().resolved.is_none());
}

fn ollama_fixture() -> (Fx, SelectionInputs) {
    let (mut fx, mut input) = fixture();
    fx.intelligence.candidates.truncate(1);
    fx.intelligence.candidates[0].harnesses = vec!["opencode".into()];
    fx.intelligence.candidates[0].provider = "ollama".into();
    fx.intelligence.candidates[0].model = "qwen3.8:27b-96k".into();
    fx.execution.harnesses = vec!["opencode".into()];
    let fx = change_confinement(&fx, Confinement::ContainerPermitted, &mut input);
    let mut h = qualified();
    h.template_harness_qualifications
        .insert(OPENCODE_OLLAMA.into(), opencode_ollama_qualification());
    h.ollama_models = vec!["qwen3.8:27b-96k".into(), "qwen3.5:9b".into()];
    input.node.harnesses = vec![h];
    input.launches = vec![prepared("opencode")];
    let mut placement = super::placement::sandbox_placement(&input, OPENCODE_VERSION);
    placement.templates[0].harnesses = vec![AdvertisedHarness {
        harness: "opencode".into(),
        version: OPENCODE_VERSION.into(),
    }];
    placement.backend = Some(BackendKind::DockerLocal);
    input.placement = Some(placement);
    let endpoint = artifact("aq.provider-record/00000000-0000-0000-0000-000000000007");
    input.credentials[1].profile = endpoint.clone();
    input.credentials[1].provider = "ollama".into();
    input.node.credential_bindings[1].credential_profile = endpoint.clone();
    input.observations[1].scope.credential_profile = endpoint;
    input.observations[1].scope.provider = "ollama".into();
    input.observations[1].scope.model = None;
    credentials::prepared_credentials(&mut input);
    (fx, input)
}

#[test]
fn ollama_uses_only_exact_node_route_and_models_without_credentials() {
    let (mut fx, mut input) = ollama_fixture();
    input.credentials.remove(0);
    input.node.credential_bindings.remove(0);
    input.observations.remove(0);
    for model in ["qwen3.8:27b-96k", "qwen3.5:9b"] {
        fx.intelligence.candidates[0].model = model.into();
        let resolved = select(&fx, &input).unwrap().resolved.unwrap();
        assert_eq!(resolved.choice.model, model);
        assert!(resolved.choice.credential_delivery.is_some());
        assert!(resolved.choice.manifest_credentials().is_empty());
        assert_eq!(resolved.credential_revision, 1);
        assert_eq!(
            resolved.choice.credential_profile,
            input.credentials.last().unwrap().profile
        );
    }
    for (provider, model, reason) in [
        (
            "openai",
            "qwen3.5:9b",
            "node_does_not_advertise_opencode_on_openai",
        ),
        (
            "ollama",
            "gpt-static",
            "node_does_not_advertise_ollama_model",
        ),
    ] {
        fx.intelligence.candidates[0].provider = provider.into();
        fx.intelligence.candidates[0].model = model.into();
        let outcome = select(&fx, &input).unwrap();
        assert!(outcome.resolved.is_none());
        assert_eq!(outcome.traces[0].reason_codes, vec![reason]);
    }
    fx.intelligence.candidates[0].provider = "ollama".into();
    fx.intelligence.candidates[0].model = "qwen3.5:9b".into();
    input.node.harnesses[0]
        .template_harness_qualifications
        .clear();
    let outcome = select(&fx, &input).unwrap();
    assert!(outcome.resolved.is_none());
    assert_eq!(
        outcome.traces[0].reason_codes,
        vec!["node_does_not_advertise_opencode_on_ollama"]
    );
    // Making the execution credential optional must not authorize OpenAI.
    fx.intelligence.candidates[0].provider = "openai".into();
    let outcome = select(&fx, &input).unwrap();
    assert!(outcome.resolved.is_none());
    assert_eq!(outcome.traces[0].state, CandidateState::MissingCredentials);
}

#[test]
fn ollama_requires_an_authorized_endpoint_and_fresh_delivery() {
    let (fx, input) = ollama_fixture();
    for missing in [
        "owner",
        "enabled",
        "provisionable",
        "binding",
        "observation",
        "profile",
    ] {
        let mut bad = input.clone();
        match missing {
            "owner" => bad.credentials[1].material_owner = None,
            "enabled" => bad.credentials[1].enabled = false,
            "provisionable" => bad.credentials[1].provisionable = false,
            "binding" => bad.node.credential_bindings[1].expires_at_ms = bad.now_ms,
            "observation" => bad.observations.clear(),
            _ => bad.credentials[1].profile = artifact("unrelated"),
        }
        assert!(select(&fx, &bad).unwrap().resolved.is_none(), "{missing}");
    }
}

#[test]
fn ollama_selection_rejects_non_catalog_route_references() {
    let (fx, input) = ollama_fixture();
    for field in ["key", "id", "version", "digest"] {
        let mut changed = input.clone();
        let qualifications = &mut changed.node.harnesses[0].template_harness_qualifications;
        let mut reference = qualifications.remove(OPENCODE_OLLAMA).unwrap();
        let key = match field {
            "key" => "unknown",
            "id" => {
                reference.id = Text::new("unknown").unwrap();
                OPENCODE_OLLAMA
            }
            "version" => {
                reference.version = Text::new("2").unwrap();
                OPENCODE_OLLAMA
            }
            "digest" => {
                reference.digest = Digest::of(b"unknown route qualification");
                OPENCODE_OLLAMA
            }
            _ => unreachable!(),
        };
        qualifications.insert(key.into(), reference);
        let outcome = select(&fx, &changed).unwrap();
        assert!(outcome.resolved.is_none(), "{field}");
        assert_eq!(
            outcome.traces[0].reason_codes,
            ["node_does_not_advertise_opencode_on_ollama"],
            "{field}"
        );
    }
}

#[test]
fn ollama_ignores_configured_openai_credentials() {
    let (mut fx, mut input) = ollama_fixture();
    fx.execution
        .credentials
        .insert("opencode".into(), "account-a".into());
    input.credentials[0].provider = "openai".into();
    for kind in [CredentialKind::ApiKey, CredentialKind::SubscriptionLogin] {
        input.credentials[0].kind = kind;
        let resolved = select(&fx, &input).unwrap().resolved.unwrap();
        assert!(resolved.choice.manifest_credentials().is_empty());
        assert!(resolved.choice.credential_delivery.is_some());
        assert_eq!(resolved.credential_revision, 1);
        assert_eq!(
            resolved.choice.credential_profile,
            input.credentials.last().unwrap().profile
        );
    }
}

#[test]
fn template_catalog_requires_exact_key_id_version_and_digest() {
    let reference = opencode_ollama_qualification();
    let known = [(OPENCODE_OLLAMA.into(), reference.clone())].into();
    assert!(resolve_template_qualifications(&known).is_ok());
    for field in ["key", "id", "version", "digest"] {
        let mut changed = reference.clone();
        let key = if field == "key" {
            "unknown"
        } else {
            OPENCODE_OLLAMA
        };
        match field {
            "id" => changed.id = Text::new("unknown").unwrap(),
            "version" => changed.version = Text::new("2").unwrap(),
            "digest" => changed.digest = Digest::of(b"unknown"),
            _ => {}
        }
        assert!(resolve_template_qualifications(&[(key.into(), changed)].into()).is_err());
    }
}

#[test]
fn ollama_missing_opencode_harness_has_specific_node_refusal() {
    let (fx, mut input) = ollama_fixture();
    input.node.harnesses.clear();
    let outcome = select(&fx, &input).unwrap();
    assert!(outcome.resolved.is_none());
    assert_eq!(
        outcome.traces[0].reason_codes,
        vec!["node_does_not_advertise_opencode_on_ollama"]
    );
}

#[test]
fn ollama_resolves_historical_picker_names_to_exact_reported_models() {
    let (mut fx, mut input) = ollama_fixture();
    let qualified = "ollama/qwen3.8:27b-96k";
    fx.intelligence.candidates[0].model = qualified.into();
    let selected = select(&fx, &input).unwrap().resolved.unwrap();
    assert_eq!(selected.choice.model, "qwen3.8:27b-96k");
    assert_eq!(selected.traces[0].model, selected.choice.model);
    assert!(selected.choice.profile_candidate_id.contains(qualified));
    input.node.harnesses[0].ollama_models.push(qualified.into());
    assert_eq!(
        select(&fx, &input).unwrap().resolved.unwrap().choice.model,
        qualified
    );
    input.node.harnesses[0].ollama_models.clear();
    assert!(select(&fx, &input).unwrap().resolved.is_none());
}

#[test]
fn local_ollama_uses_the_authenticated_node_sandbox_without_delegated_placement() {
    let (fx, mut input) = ollama_fixture();
    input.placement = None;
    let choice = select(&fx, &input).unwrap().resolved.unwrap().choice;
    assert!(choice.is_local_ollama());
    let mut missing = input.clone();
    missing.node.harnesses[0].bundle = None;
    assert!(select(&fx, &missing).unwrap().resolved.is_none());
    let mut missing = input.clone();
    missing.node.harnesses[0].capabilities.clear();
    assert!(select(&fx, &missing).unwrap().resolved.is_none());
    let mut missing = input.clone();
    missing.node.harnesses[0].ollama_models.clear();
    assert!(select(&fx, &missing).unwrap().resolved.is_none());
    let denied = change_confinement(&fx, Confinement::NativeRequired, &mut input);
    assert!(select(&denied, &input).unwrap().resolved.is_none());
}

const MAGNITUDE_QWEN4: &str =
    "magnitude/hf:magnitudedev/Qwen4-35B-A3B-GGUF/NVFP4/Qwen4-35B-A3B-NVFP4-00001-of-00002.gguf";

#[test]
fn magnitude_requires_its_exact_route_and_model_on_the_same_local_worker() {
    let (mut fx, mut input) = ollama_fixture();
    input.placement = None;
    fx.intelligence.candidates[0].model = MAGNITUDE_QWEN4.into();
    let magnitude = opencode_magnitude_qualification();
    assert_eq!(
        magnitude.digest.as_str(),
        "d87784a375bcfa1b250dd508ef2ea994e7c0d5330e684de8ebeee75693cabc48"
    );
    assert!(
        resolve_template_qualifications(&[(OPENCODE_MAGNITUDE.into(), magnitude.clone())].into())
            .is_err()
    );
    // An Ollama tag alone must not route this request.
    input.node.harnesses[0]
        .ollama_models
        .push(MAGNITUDE_QWEN4.into());
    let missing = select(&fx, &input).unwrap();
    assert!(missing.resolved.is_none());
    assert_eq!(
        missing.traces[0].reason_codes,
        ["node_does_not_advertise_magnitude_model"]
    );
    assert!(
        !opencode_local_models(input.node.harnesses[0].clone())
            .contains(&MAGNITUDE_QWEN4.to_string())
    );

    input.node.harnesses[0]
        .template_harness_qualifications
        .insert(OPENCODE_MAGNITUDE.into(), magnitude);
    let installed = &input.node.harnesses[0];
    resolve_template_qualifications(&installed.template_harness_qualifications).unwrap();
    assert_eq!(
        opencode_local_models(installed.clone()),
        installed.ollama_models
    );
    let choice = select(&fx, &input).unwrap().resolved.unwrap().choice;
    assert_eq!(choice.model, MAGNITUDE_QWEN4);
    assert_eq!(choice.provider, "ollama");
    assert!(choice.is_local_ollama());
    assert!(choice.manifest_credentials().is_empty());
    assert_eq!(choice.credential_profile, input.credentials[1].profile);
    assert!(check_opencode_provider(installed, "openai", MAGNITUDE_QWEN4).is_err());

    let mut drift = installed.clone();
    drift
        .template_harness_qualifications
        .get_mut(OPENCODE_MAGNITUDE)
        .unwrap()
        .digest = Digest::of(b"changed");
    assert!(resolve_template_qualifications(&drift.template_harness_qualifications).is_err());
    assert!(check_opencode_provider(&drift, "ollama", MAGNITUDE_QWEN4).is_err());
    // A fresh report dropping the exact model closes the grant fence.
    input.node.harnesses[0].ollama_models.pop();
    assert!(select(&fx, &input).unwrap().resolved.is_none());
    assert!(check_opencode_provider(&input.node.harnesses[0], "ollama", MAGNITUDE_QWEN4).is_err());
    fx.intelligence.candidates[0].model = "qwen3.5:9b".into();
    assert_eq!(
        select(&fx, &input).unwrap().resolved.unwrap().choice.model,
        "qwen3.5:9b"
    );
}

#[test]
fn reserved_aliases_are_never_normalized_to_an_ollama_or_magnitude_route() {
    let (mut fx, mut input) = ollama_fixture();
    let h = &mut input.node.harnesses[0];
    h.template_harness_qualifications.insert(
        OPENCODE_MAGNITUDE.into(),
        opencode_magnitude_qualification(),
    );
    h.ollama_models.push(MAGNITUDE_QWEN4.into());
    for alias in [
        format!("ollama/{MAGNITUDE_QWEN4}"),
        MAGNITUDE_QWEN4.trim_start_matches("magnitude/").into(),
        MAGNITUDE_QWEN4.to_ascii_uppercase(),
        "magnitude/hf:magnitudedev/../other".into(),
        "magnitude/hf:magnitudedev/".into(),
        "magnitude/qwen3.5:9b".into(),
    ] {
        fx.intelligence.candidates[0].model = alias.clone();
        assert!(select(&fx, &input).unwrap().resolved.is_none(), "{alias}");
        input.node.harnesses[0].ollama_models.push(alias.clone());
        assert!(select(&fx, &input).unwrap().resolved.is_none(), "{alias}");
        assert!(!opencode_local_models(input.node.harnesses[0].clone()).contains(&alias));
    }
}

#[path = "opencode_qualification.rs"]
mod qualification;
