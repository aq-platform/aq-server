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
    h
}

#[test]
fn catalog_refuses_unknown_versions_adapters_and_missing_confinement() {
    let mut h = qualified();
    assert_eq!(validate_opencode(&h), Ok(()));
    for version in ["", "unknown", "1.18.34", "1.18.36", "latest"] {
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
