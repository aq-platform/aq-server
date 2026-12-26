use super::*;

/// Spec 0011 §4: two installed harnesses (`claude` and `codex`) for the
/// primary candidate, so a route can choose between them.
fn two_harnesses() -> (Fx, SelectionInputs) {
    let (mut fx, mut input) = fixture();
    fx.intelligence.candidates[0]
        .harnesses
        .push("claude".into());
    fx.execution.harnesses.push("claude".into());
    fx.execution
        .credentials
        .insert("claude".into(), "account-a".into());
    input.node.harnesses.push(installed("claude"));
    input.launches.push(prepared("claude"));
    (fx, input)
}
fn route(edit: impl FnOnce(&mut RouteLimits)) -> Option<RouteLimits> {
    let mut route = RouteLimits::default();
    edit(&mut route);
    Some(route)
}
#[test]
fn legacy_preferences_do_not_prioritize_a_provider() {
    let (catalog, mut input) = fixture();
    input.route = route(|r| {
        r.pinned = true;
        r.providers = vec!["fixture-b".into()];
        r.harnesses = vec!["gemini".into()];
    });
    assert_eq!(
        select(&catalog, &input)
            .unwrap()
            .resolved
            .unwrap()
            .choice
            .provider,
        "fixture-a"
    );
}

/// An advertised and qualified sandbox harness can honor the queued route's preference.
#[test]
fn node_advertising_both_sandbox_harnesses_is_selected_for_either() {
    let (catalog, mut input) = two_harnesses();
    let catalog = change_confinement(&catalog, Confinement::Container, &mut input);
    for harness in &mut input.node.harnesses {
        harness.adapter.id = aq_session_protocol::Text::new(match harness.harness.as_str() {
            "codex" => NODE_SANDBOX_CODEX_ADAPTER,
            _ => NODE_SANDBOX_ADAPTER,
        })
        .unwrap();
        harness.capabilities = vec![aq_session_protocol::Capability {
            id: aq_session_protocol::Text::new("aq.harness.container-confinement").unwrap(),
            version: 1,
        }];
    }
    for harness in &mut input.node.harnesses {
        if let Some(h) = aq_harness_catalog::catalog().harness(&harness.harness) {
            harness.cli_version = h.cli_version.clone();
            harness.bundle = Some(harness_catalog::BundleInventory {
                installed: true,
                version: h.cli_version.clone(),
                bundle_digest: Some(h.bundle.archive_sha256.clone()),
                runnable_models: h.runnable_models(&h.cli_version),
                unsupported_models: Some(h.unsupported_models(&h.cli_version)),
            });
        }
    }
    for harness in ["codex", "claude"] {
        input.route = route(|r| {
            r.balancing = Some(BalancingPolicy {
                required_harnesses: vec![harness.into()],
                ..Default::default()
            })
        });
        let chosen = select(&catalog, &input).unwrap().resolved.unwrap().choice;
        assert_eq!(chosen.harness, harness);
    }
    // A worker still advertising the preceding Claude bundle cannot serve the
    // refreshed route. CLI version and archive digest must move together.
    let claude = input
        .node
        .harnesses
        .iter()
        .position(|h| h.harness == "claude")
        .unwrap();
    let current = input.node.harnesses[claude].clone();
    input.node.harnesses[claude].cli_version = "2.1.318".into();
    input.node.harnesses[claude]
        .bundle
        .as_mut()
        .unwrap()
        .version = "2.1.318".into();
    assert!(select(&catalog, &input).unwrap().resolved.is_none());
    input.node.harnesses[claude] = current.clone();
    input.node.harnesses[claude]
        .bundle
        .as_mut()
        .unwrap()
        .bundle_digest = Some("0".repeat(64));
    assert!(select(&catalog, &input).unwrap().resolved.is_none());
    input.node.harnesses[claude] = current;
    assert_eq!(
        select(&catalog, &input)
            .unwrap()
            .resolved
            .unwrap()
            .choice
            .harness,
        "claude"
    );
    // Without the sandbox adapter identity the Codex harness is refused.
    input.node.harnesses[0].adapter.id =
        aq_session_protocol::Text::new("aq.codex-result-local-adapter").unwrap();
    input.route = route(|r| {
        r.balancing = Some(BalancingPolicy {
            required_harnesses: vec!["codex".into()],
            ..Default::default()
        })
    });
    assert!(select(&catalog, &input).unwrap().resolved.is_none());
    input.node.harnesses.retain(|h| h.harness == "codex");
    assert!(select(&catalog, &input).unwrap().resolved.is_none());
}

fn owner(harnesses: &[&str], providers: &[&str]) -> Option<RouteLimits> {
    let route = aq_routing::CompactRoute {
        balancing: None,
        c: "standard-high".parse().unwrap(),
        h: harnesses.iter().map(|h| h.to_string()).collect(),
        p: providers.iter().map(|p| p.to_string()).collect(),
        pf: vec![],
        l: None,
        i: aq_routing::ProviderIntent::Any,
        d: None,
        s: aq_routing::Source::Owner,
        n: 1,
        a: 0,
        input_changed: false,
        e: None,
    };
    Some(route.limits())
}

/// An owner route (`task.route.set`) limits the harness and provider, also on a
/// retry: its stored lists, not a router's legacy preferences, filter candidates.
#[test]
fn an_owner_routes_harnesses_and_providers_limit_selection() {
    let (catalog, mut input) = two_harnesses();
    let unrouted = select(&catalog, &input).unwrap().resolved.unwrap().choice;
    assert_eq!(unrouted.harness, "codex");
    input.route = owner(&["claude"], &[]);
    let chosen = select(&catalog, &input).unwrap().resolved.unwrap().choice;
    assert_eq!(chosen.harness, "claude");
    input.route = owner(&[], &["fixture-b"]);
    let chosen = select(&catalog, &input).unwrap().resolved.unwrap().choice;
    assert_eq!(chosen.provider, "fixture-b");
    // A node without the routed harness serves no candidate for the route.
    input.route = owner(&["claude"], &[]);
    input.node.harnesses.retain(|h| h.harness != "claude");
    let outcome = select(&catalog, &input).unwrap();
    assert!(outcome.resolved.is_none());
    assert_eq!(route_refusal(&outcome), Some(RouteRefusal::AllExcluded));
}

#[test]
fn owner_harness_order_applies_to_candidates_with_capacity() {
    use std::collections::BTreeMap;

    let (catalog, mut input) = fixture();
    input.route = owner(&["gemini", "codex"], &[]);
    let launch = catalog.launch();
    let choose = |capped: Option<&str>| {
        let capacity = capped
            .into_iter()
            .map(|provider| (provider.to_owned(), "swarm_concurrency_limit_reached"))
            .collect::<BTreeMap<_, _>>();
        let result = select_for_offer_with_capacity(&launch, &input, &capacity).unwrap();
        assert!(result.reason_codes.is_empty());
        result.resolved.unwrap().choice.harness
    };
    assert_eq!(choose(Some("fixture-a")), "gemini");
    assert_eq!(choose(None), "gemini");
    assert_eq!(choose(Some("fixture-b")), "codex");
}

#[test]
fn legacy_harness_preferences_leave_deterministic_ties_in_profile_order() {
    let (catalog, mut input) = two_harnesses();
    let first = select(&catalog, &input).unwrap().resolved.unwrap().choice;
    input.route = route(|r| r.prefer = vec!["claude".into(), "gemini".into()]);
    assert_eq!(
        select(&catalog, &input)
            .unwrap()
            .resolved
            .unwrap()
            .choice
            .candidate_id,
        first.candidate_id
    );
}
#[test]
fn the_server_fixture_inputs_roundtrip_and_a_route_changes_their_digest() {
    // Golden: the server's frozen fixture inputs.
    let golden: serde_json::Value = serde_json::from_str(include_str!(
        "../../../aq-server/tests/fixtures/selection-v2.json"
    ))
    .unwrap();
    let input: SelectionInputs = serde_json::from_value(golden["inputs"].clone()).unwrap();
    assert!(input.route.is_none());
    let encoded = serde_json::to_value(&input).unwrap();
    assert_eq!(encoded, golden["inputs"]);
    assert_eq!(
        aq_selection::digest(&input).unwrap(),
        aq_selection::digest(&golden["inputs"]).unwrap()
    );
    assert!(encoded.get("route").is_none());
    // A route that restricts nothing still changes the snapshot it is part of.
    let mut routed = input.clone();
    routed.route = Some(RouteLimits::default());
    assert_ne!(
        aq_selection::digest(&routed).unwrap(),
        aq_selection::digest(&input).unwrap()
    );
}
/// The fixture whose first candidate (`primary`, fixture-a) lists only a harness the
/// execution profile may use but the node has not installed, so it has no installed
/// launch (a placeholder row); `fallback` (fixture-b) stays eligible. `fallback_on` is
/// the policy's.
fn primary_not_installed(fallback_on: Vec<FallbackReason>) -> (Fx, SelectionInputs) {
    let (mut fx, input) = fixture();
    fx.intelligence.candidates[0].harnesses = vec!["claude".into()];
    fx.execution.harnesses.push("claude".into());
    (fx.execution.credentials).insert("claude".into(), "account-a".into());
    fx.policy.fallback_on = fallback_on;
    (fx, input)
}
#[test]
fn unavailable_composition_does_not_turn_a_legacy_preference_into_a_pin() {
    let (catalog, mut input) = primary_not_installed(Vec::new());
    input.route = route(|r| {
        r.pinned = true;
        r.providers = vec!["fixture-a".into()];
        r.harnesses = vec!["claude".into()];
    });
    let out = select(&catalog, &input).unwrap();
    assert_eq!(out.resolved.unwrap().choice.provider, "fixture-b");
    assert!(out.traces.iter().any(|trace| {
        trace.provider == "fixture-a" && trace.state == CandidateState::Unsupported
    }));
}

#[test]
fn capacity_can_use_another_provider_under_a_strict_queued_profile() {
    let (catalog, mut input) = fixture();
    input.route = route(|r| r.providers = vec!["fixture-a".into(), "fixture-b".into()]);
    let capacity =
        std::collections::BTreeMap::from([("fixture-a".into(), "swarm_concurrency_limit_reached")]);
    let mut strict = policy();
    strict
        .fallback_on
        .retain(|reason| *reason != FallbackReason::Unavailable);
    let catalog = change_policy(&catalog, strict, &mut input);
    assert_eq!(
        select(&catalog, &input)
            .unwrap()
            .resolved
            .unwrap()
            .choice
            .provider,
        "fixture-a"
    );
    let queued = select_for_offer_with_capacity(&catalog.launch(), &input, &capacity).unwrap();
    assert_eq!(queued.resolved.unwrap().choice.provider, "fixture-b");
    assert!(queued.traces.iter().any(|trace| {
        trace.provider == "fixture-a"
            && trace.state == CandidateState::Unavailable
            && trace
                .reason_codes
                .iter()
                .any(|r| r == "swarm_concurrency_limit_reached")
    }));

    input.credentials[1].enabled = false;
    let blocked = select_for_offer_with_capacity(&catalog.launch(), &input, &capacity).unwrap();
    assert!(blocked.resolved.is_none(), "{blocked:?}");
}

#[test]
fn an_unavailable_preferred_model_does_not_hide_an_eligible_model_of_that_provider() {
    let (mut catalog, mut input) = fixture();
    let mut alternate = catalog.intelligence.candidates[0].clone();
    alternate.model = "model-a-alternate".into();
    catalog.intelligence.candidates.insert(1, alternate);
    catalog.policy.fallback_on.clear();
    catalog.policy.allow_unknown_availability = true;
    input.observations[0].state = Availability::QuotaUnavailable;
    input.observations[0].cooldown_until_ms = 5000;
    input.route = route(|r| r.providers = vec!["fixture-a".into(), "fixture-b".into()]);
    let out = select(&catalog, &input).unwrap();
    let choice = out.resolved.unwrap().choice;
    assert_eq!(choice.provider, "fixture-a");
    assert_eq!(choice.model, "model-a-alternate");
}

#[test]
fn only_an_explicit_opt_out_removes_a_class_from_the_automatic_catalog() {
    use aq_profiles::roles::RoutingApproval;
    use serde_json::json;
    let mut level = fixture().0.intelligence;
    level.id = "simple-low".into();
    let mut explicit = level.clone();
    explicit.id = "simple-medium".into();
    explicit.candidates[0].provider = "explicit-only".into();
    let approval = RoutingApproval {
        max_risk: "low".into(),
        capabilities: vec![],
    };
    let mut helper = level.clone();
    helper.id = "helper".into();
    helper.candidates[0].routing = Some(approval.clone());

    let legacy = automatic_routing_options([&helper, &level, &explicit]);
    assert_eq!(
        legacy.facts()["levels"],
        json!(["simple-low", "simple-medium"])
    );
    assert_eq!(legacy, automatic_routing_options([&level, &explicit]));
    let prior = automatic_routing_options([&level]);
    assert_eq!(prior.offers().count(), 2);

    level.candidates[0].routing = Some(approval);
    assert_eq!(
        legacy,
        automatic_routing_options([&helper, &explicit, &level])
    );
    explicit.automatic_routing = false;
    let qualified = automatic_routing_options([&helper, &explicit, &level]);
    assert_eq!(qualified, prior);
    assert_eq!(qualified.facts(), prior.facts());
    assert!(
        !qualified
            .classes
            .contains_key(&"simple-medium".parse().unwrap())
    );
}
