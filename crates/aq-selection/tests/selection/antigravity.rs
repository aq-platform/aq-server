use super::*;
use aq_selection::harness_catalog::*;

fn qualified() -> InstalledHarness {
    let mut h = installed("antigravity");
    h.cli_version = ANTIGRAVITY_VERSION.into();
    h.adapter.id = Text::new(ANTIGRAVITY_ADAPTER).unwrap();
    h.capabilities.push(aq_session_protocol::Capability {
        id: Text::new("aq.harness.container-confinement").unwrap(),
        version: 1,
    });
    let catalog = aq_harness_catalog::catalog()
        .harness("antigravity")
        .unwrap();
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
    assert_eq!(
        ANTIGRAVITY_ADAPTER,
        "aq.antigravity-docker-result-local-adapter"
    );
    let mut h = qualified();
    assert_eq!(validate_antigravity(&h), Ok(()));
    for version in ["1.5.24", "1.5.26"] {
        h.cli_version = version.into();
        assert_eq!(validate_antigravity(&h), Ok(()));
    }
    for version in ["", "unknown", "1.*.0", "1.2", "latest"] {
        h.cli_version = version.into();
        assert_eq!(validate_antigravity(&h), Err(AntigravityError::Version));
    }
    h = qualified();
    h.adapter = artifact("unknown-adapter");
    assert_eq!(validate_antigravity(&h), Err(AntigravityError::Adapter));
    h.adapter = artifact("aq.antigravity-result-local-adapter");
    assert_eq!(validate_antigravity(&h), Err(AntigravityError::Adapter));
    h = qualified();
    h.capabilities.push(aq_session_protocol::Capability {
        id: Text::new("aq.harness.confined-worktree").unwrap(),
        version: 1,
    });
    assert_eq!(validate_antigravity(&h), Err(AntigravityError::Confinement));
    h.capabilities.clear();
    assert_eq!(validate_antigravity(&h), Err(AntigravityError::Confinement));
}

fn antigravity_fixture() -> (Fx, SelectionInputs) {
    let (mut fx, mut input) = fixture();
    fx.intelligence.candidates[0].harnesses = vec!["antigravity".into()];
    fx.intelligence.candidates[0].provider = "google".into();
    fx.intelligence.candidates[0].model = ANTIGRAVITY_MODELS[0].into();
    fx.intelligence.candidates[0].reasoning = "default".into();
    fx.execution.harnesses = vec!["antigravity".into()];
    fx.execution
        .credentials
        .insert("antigravity".into(), "account-a".into());
    let fx = change_confinement(&fx, Confinement::ContainerPermitted, &mut input);
    input.credentials[0].provider = "google".into();
    input.observations[0].scope.provider = "google".into();
    input.observations[0].scope.model = Some(ANTIGRAVITY_MODELS[0].into());
    super::credentials::prepared_credentials(&mut input);
    input.node.harnesses = vec![qualified()];
    input.launches = vec![prepared("antigravity")];
    let mut placement = super::placement::sandbox_placement(&input, ANTIGRAVITY_VERSION);
    placement.templates[0].harnesses = vec![AdvertisedHarness {
        harness: "antigravity".into(),
        version: ANTIGRAVITY_VERSION.into(),
    }];
    placement.backend = Some(BackendKind::DockerLocal);
    input.placement = Some(placement);
    let route = aq_routing::Route {
        harnesses: vec!["antigravity".into()],
        providers: vec!["google".into()],
        ..serde_json::from_value(serde_json::json!({
            "class":"standard-high", "harnesses":[], "providers":[], "prefer":[],
            "lane":null, "provider_intent":"any", "reasons":[], "classification":null,
            "policy_digest":null, "structure_revision":null, "source":"owner", "ended_attempts":0,
            "judgment":null, "environment":null
        }))
        .unwrap()
    };
    input.route = Some(route.compact(1).unwrap().limits());
    (fx, input)
}

#[test]
fn owner_route_selects_only_the_qualified_advertised_container() {
    let (fx, mut input) = antigravity_fixture();
    let outcome = select(&fx, &input).unwrap();
    assert!(outcome.resolved.is_some(), "{outcome:?}");
    let choice = outcome.resolved.unwrap().choice;
    assert_eq!(
        (&*choice.harness, &*choice.provider, &*choice.cli_version),
        ("antigravity", "google", ANTIGRAVITY_VERSION)
    );
    assert_eq!(recheck(input.placement.as_ref().unwrap(), &choice), Ok(()));
    // Bundled Antigravity 1.5.25 needs no per-template harness opt-in.
    let mut bundled = input.clone();
    let placement = bundled.placement.as_mut().unwrap();
    placement.node_harnesses = Some(placement.templates[0].harnesses.clone());
    placement.templates[0].harnesses.clear();
    assert!(select(&fx, &bundled).unwrap().resolved.is_some());
    assert_eq!(
        recheck(bundled.placement.as_ref().unwrap(), &choice),
        Ok(())
    );
    bundled.placement.as_mut().unwrap().node_harnesses = Some(vec![]);
    assert!(select(&fx, &bundled).unwrap().resolved.is_none());
    assert_eq!(
        recheck(bundled.placement.as_ref().unwrap(), &choice),
        Err("node_missing_selected_harness_version")
    );

    let mut subscription = input.clone();
    subscription.credentials[0].kind = CredentialKind::SubscriptionLogin;
    assert!(select(&fx, &subscription).unwrap().resolved.is_some());
    for (model, api_key, signed_in) in [
        ("gemini-4-argon-high", true, false),
        ("gemini-pro-orchestrator", false, true),
        ("claude-opus-5-5-medium", false, true),
    ] {
        let mut changed = fx.clone();
        changed.intelligence.candidates[0].model = model.into();
        for (mut routed, expected) in [(input.clone(), api_key), (subscription.clone(), signed_in)]
        {
            routed.observations[0].scope.model = Some(model.into());
            let outcome = select(&changed, &routed).unwrap();
            assert_eq!(outcome.resolved.is_some(), expected, "{model}: {outcome:?}");
        }
    }
    // A 0.1.1 node reports a smaller exhaustive model list at the same CLI and bundle pin.
    let mut legacy = subscription.clone();
    legacy.node.harnesses[0]
        .bundle
        .as_mut()
        .unwrap()
        .runnable_models = Some(vec![ANTIGRAVITY_MODELS[0].into()]);
    assert!(select(&fx, &legacy).unwrap().resolved.is_some());
    let mut expanded = fx.clone();
    expanded.intelligence.candidates[0].model = "gemini-pro-orchestrator".into();
    legacy.observations[0].scope.model = Some("gemini-pro-orchestrator".into());
    let outcome = select(&expanded, &legacy).unwrap();
    assert!(outcome.resolved.is_none());
    assert!(outcome.traces.iter().any(|t| {
        t.reason_codes
            .iter()
            .any(|r| r == "harness_model_unsupported")
    }));
    subscription.node.material_delivery = None;
    assert!(select(&fx, &subscription).unwrap().resolved.is_none());
    let mut no_lease = input.clone();
    no_lease.node.material_delivery = None;
    assert!(select(&fx, &no_lease).unwrap().resolved.is_none());
    let mut native_backend = input.clone();
    native_backend.placement.as_mut().unwrap().backend = None;
    assert!(select(&fx, &native_backend).unwrap().resolved.is_none());
    assert_eq!(
        recheck(native_backend.placement.as_ref().unwrap(), &choice),
        Err("antigravity_confinement_unqualified")
    );
    let mut unknown = fx.clone();
    unknown.intelligence.candidates[0].model = "gemini-4-neon".into();
    assert!(select(&unknown, &input).unwrap().resolved.is_none());
    let mut drift = input.clone();
    drift.node.harnesses[0].cli_version = "1.5.24".into();
    drift.placement.as_mut().unwrap().templates[0].harnesses[0].version = "1.5.24".into();
    let actual = select(&fx, &drift).unwrap().resolved.unwrap().choice;
    assert_eq!(actual.cli_version, "1.5.24");
    assert_eq!(recheck(drift.placement.as_ref().unwrap(), &actual), Ok(()));
    // A conflicting template still cannot supply the advertised release.
    for version in ["1.5.24", "unknown"] {
        let mut changed = input.clone();
        changed.node.harnesses[0].cli_version = version.into();
        assert!(select(&fx, &changed).unwrap().resolved.is_none());
    }
    // A node-owned sandbox has no placement; its snapshot alone qualifies it.
    let mut absent = input.clone();
    absent.placement = None;
    assert!(select(&fx, &absent).unwrap().resolved.is_some());
    absent.node.harnesses[0].capabilities.clear();
    assert!(select(&fx, &absent).unwrap().resolved.is_none());
    let mut wrong = input.clone();
    wrong.placement.as_mut().unwrap().templates[0].harnesses[0].version = "1.5.24".into();
    assert!(select(&fx, &wrong).unwrap().resolved.is_none());
    assert_eq!(
        recheck(wrong.placement.as_ref().unwrap(), &choice),
        Err("template_missing_selected_harness_version")
    );
    for confinement in [Confinement::Native, Confinement::NativeRequired] {
        let denied = change_confinement(&fx, confinement, &mut input);
        for kind in [CredentialKind::ApiKey, CredentialKind::SubscriptionLogin] {
            input.credentials[0].kind = kind;
            assert!(select(&denied, &input).unwrap().resolved.is_none());
        }
    }
    input.node.harnesses[0].capabilities.clear();
    assert!(select(&fx, &input).unwrap().resolved.is_none());
}

#[test]
fn models_and_api_key_proxy_mapping_are_exact() {
    assert!(serde_json::from_value::<CredentialKind>(serde_json::json!("adc")).is_err());
    for model in ANTIGRAVITY_MODELS {
        if !model.starts_with("gemini-3.") {
            assert_eq!(validate_antigravity_model(model), Ok(()));
        }
    }
    for model in [
        "gemini-3.8-flash-high",
        "gemini-3.8-flash-medium",
        "gemini-3.8-flash-low",
        "gemini-3.7-flash-high",
        "gemini-3.7-flash-medium",
        "gemini-3.7-flash-low",
        "gemini-3.6-flash-high",
        "gemini-3.6-flash-medium",
        "gemini-3.6-flash-low",
        "gemini-3.1-pro-high",
        "gemini-3.1-pro-low",
        "gemini-4-neon",
        "gemini-4-neon-max",
        "unknown",
        "google/gemini-4-neon-high",
    ] {
        assert_eq!(
            validate_antigravity_model(model),
            Err(AntigravityError::Model)
        );
    }
    assert_eq!(
        AntigravityRoute::resolve("google", CredentialKind::ApiKey),
        Ok(AntigravityRoute::GeminiApiProxy)
    );
    assert_eq!(
        serde_json::to_value(AntigravityRoute::GeminiApiProxy).unwrap(),
        "gemini-api-proxy"
    );
    assert_eq!(
        AntigravityRoute::resolve("google", CredentialKind::SubscriptionLogin),
        Ok(AntigravityRoute::Subscription)
    );
    assert_eq!(
        serde_json::to_value(AntigravityRoute::Subscription).unwrap(),
        "subscription"
    );
    for (provider, kind) in [
        ("adc", CredentialKind::ApiKey),
        ("openai", CredentialKind::ApiKey),
    ] {
        assert_eq!(
            AntigravityRoute::resolve(provider, kind),
            Err(AntigravityError::Route)
        );
    }
}

#[test]
fn qualification_archive_and_binary_pin_are_exact() {
    assert_eq!(ANTIGRAVITY_VERSION, "1.5.25");
    assert_eq!(
        ANTIGRAVITY_ARCHIVE_URL,
        "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.25-4542227695927296/linux-x64/cli_linux_x64.tar.gz"
    );
    assert_eq!(
        ANTIGRAVITY_ARCHIVE_SHA256,
        "1b46028b579c9e14ddff352caa5d921a4e9c6bd81cdfa936ab4c48ec5c217210"
    );
    assert_eq!(ANTIGRAVITY_ARCHIVE_MEMBER, "antigravity");
    assert_eq!(
        ANTIGRAVITY_BINARY_SHA256,
        "f3eb9b40b736feb411c086e41f2bb314af91470c60d4fe1973125482f983e449"
    );
    assert_eq!(
        ANTIGRAVITY_INSTALL_PATH,
        "/opt/aq/harnesses/antigravity/agy"
    );
}

#[test]
fn current_gemini_families_are_catalogued() {
    for family in ["neon", "carbon", "hydrogen"] {
        for variant in ["low", "medium", "high"] {
            let model = format!("gemini-4-{family}-{variant}");
            assert_eq!(validate_antigravity_model(&model), Ok(()));
        }
    }
    for family in ["neon", "hydrogen"] {
        assert_eq!(
            validate_antigravity_model(&format!("gemini-4-{family}-xhigh")),
            Ok(())
        );
    }
}

#[test]
fn pool_exhaustion_defers_siblings_and_allows_other_pools_and_accounts() {
    use aq_selection::antigravity_quota::{Reading, Window};

    let (mut fx, mut input) = antigravity_fixture();
    input.credentials[0].kind = CredentialKind::SubscriptionLogin;
    input.observations[0].scope.model = None;
    for (reported, sibling, other_pool_model) in [
        (
            "gemini-4-neon-high",
            "gemini-4-neon-low",
            "claude-opus-5-5-medium",
        ),
        (
            "claude-opus-5-5-high",
            "claude-sonnet-5-5-medium",
            "gemini-4-neon-high",
        ),
    ] {
        for window in Window::ALL {
            let mut input = input.clone();
            let mut reading = input.observations[0].clone();
            let observation_id = uuid::Uuid::new_v4();
            reading.observation_id = observation_id;
            reading.scope.model = Some(reported.into());
            reading.cooldown_until_ms = reading.received_at_ms;
            reading.antigravity_quota = Some(Reading {
                window,
                remaining_percent: 0.0,
                resets_at_ms: input.now_ms + 1,
            });
            input.observations.push(reading);
            fx.intelligence.candidates[0].model = sibling.into();
            let blocked = select(&fx, &input).unwrap();
            assert!(blocked.resolved.is_none(), "{blocked:?}");
            assert!(
                blocked.traces.iter().any(|trace| {
                    trace.state == CandidateState::Unavailable
                        && trace.reason_codes == [window.exhaustion_reason()]
                        && trace.observation_ids == [observation_id]
                }),
                "{blocked:?}"
            );

            fx.intelligence.candidates[0].model = other_pool_model.into();
            assert!(select(&fx, &input).unwrap().resolved.is_some());
            fx.intelligence.candidates[0].model = sibling.into();

            let mut other_account = input.clone();
            other_account
                .observations
                .last_mut()
                .unwrap()
                .scope
                .account_reference = "other-account".into();
            assert!(select(&fx, &other_account).unwrap().resolved.is_some());

            let mut after_reset = input.clone();
            after_reset.now_ms += 1;
            assert!(select(&fx, &after_reset).unwrap().resolved.is_some());
        }
    }
}

#[test]
fn pool_reports_cannot_supply_an_availability_attestation() {
    use aq_selection::antigravity_quota::{Reading, Window};

    let (fx, mut input) = antigravity_fixture();
    input.observations[0].cooldown_until_ms = input.observations[0].received_at_ms;
    input.observations[0].antigravity_quota = Some(Reading {
        window: Window::Weekly,
        remaining_percent: 50.0,
        resets_at_ms: input.now_ms + 1,
    });
    let distinct = select(&fx, &input).unwrap();
    assert!(distinct.resolved.is_none(), "{distinct:?}");
}

#[test]
fn claude_on_antigravity_balances_and_limits_on_its_own_pool() {
    let (mut fx, mut input) = antigravity_fixture();
    input.credentials[0].kind = CredentialKind::SubscriptionLogin;
    fx.intelligence.candidates[0].model = "claude-opus-5-5-medium".into();
    input.observations[0].scope.model = Some("claude-opus-5-5-medium".into());
    let account = input.credentials[0].account_reference.clone();
    let measured = |provider: &str, used: f64, cell_limit| ProviderMeasurement {
        provider: provider.into(),
        account_reference: account.clone(),
        cell_limit,
        usage: Some(UsageMeasurement {
            window_id: provider.into(),
            used_percent: used,
            observed_at_ms: input.now_ms,
            resets_at_ms: input.now_ms + 3_600_000,
        }),
        ..Default::default()
    };
    // The Gemini pool is paused and nearly spent; the Claude-and-GPT pool is not.
    input.balancing = Some(BalancingSnapshot {
        policy: BalancingPolicy::default(),
        providers: vec![
            measured("google", 99.0, Some(0)),
            measured("google-claude", 10.0, None),
        ],
        ..Default::default()
    });
    let outcome = select(&fx, &input).unwrap();
    assert_eq!(outcome.resolved.unwrap().choice.provider, "google");
    let trace = outcome.traces[0].balancing.as_ref().unwrap();
    assert_eq!(trace.measurement.provider, "google-claude");
    assert_eq!(trace.measurement.usage.as_ref().unwrap().used_percent, 10.0);

    // Its own limit pauses it.
    input.balancing.as_mut().unwrap().providers[1].cell_limit = Some(0);
    let paused = select(&fx, &input).unwrap();
    assert!(paused.resolved.is_none(), "{paused:?}");
    assert_eq!(
        paused.traces[0].reason_codes,
        ["swarm_concurrency_limit_reached"]
    );
}
