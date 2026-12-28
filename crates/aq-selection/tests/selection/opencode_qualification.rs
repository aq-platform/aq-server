use super::*;
use aq_profiles::roles::RoutingApproval;
use aq_routing::{Locality, Qualification, Risk};

fn mixed() -> (Fx, SelectionInputs) {
    let (mut fx, mut input) = ollama_fixture();
    // Ordinary OpenCode work uses the exact qualified Qwen4 Magnitude model.
    fx.intelligence.candidates[0].model = MAGNITUDE_QWEN4.into();
    input.node.harnesses[0].ollama_models = vec![MAGNITUDE_QWEN4.into()];
    input.node.harnesses[0]
        .template_harness_qualifications
        .insert(
            OPENCODE_MAGNITUDE.into(),
            opencode_magnitude_qualification(),
        );
    // A single authenticated worker can run a remote model or a local one.
    // The remote model is first in the profile and would win an exact tie.
    let (remote, _) = fixture();
    fx.intelligence
        .candidates
        .insert(0, remote.intelligence.candidates[0].clone());
    fx.execution.harnesses.push("codex".into());
    input.node.harnesses.push(installed("codex"));
    input.launches.push(prepared("codex"));
    input.placement = None;
    for candidate in &mut fx.intelligence.candidates {
        candidate.routing = Some(RoutingApproval {
            max_risk: "medium".into(),
            capabilities: vec!["checkout_write".into(), "git_history".into()],
        });
    }
    input.route = Some(RouteLimits {
        balancing: Some(BalancingPolicy {
            qualification: Some(Qualification {
                risk: Risk::Low,
                locality: Locality::PreferLocal,
                capabilities: vec!["git_history".into()],
            }),
            ..Default::default()
        }),
        ..Default::default()
    });
    (fx, input)
}

fn policy(input: &mut SelectionInputs) -> &mut BalancingPolicy {
    input.route.as_mut().unwrap().balancing.as_mut().unwrap()
}

fn chosen(fx: &Fx, input: &SelectionInputs) -> String {
    let out = select(fx, input).unwrap();
    out.resolved
        .unwrap_or_else(|| panic!("{:?}", out.traces))
        .choice
        .model
}

#[test]
fn approved_local_preference_is_bounded_by_policy_and_existing_owner_choices() {
    let (fx, mut input) = mixed();
    for risk in [Risk::Low, Risk::Medium] {
        policy(&mut input).qualification.as_mut().unwrap().risk = risk;
        let selected = select(&fx, &input).unwrap().resolved.unwrap();
        assert!(selected.choice.is_local_ollama());
        assert_eq!(selected.choice.model, MAGNITUDE_QWEN4);
        assert!(selected.choice.manifest_credentials().is_empty());
        assert!(
            selected.traces[0]
                .reason_codes
                .contains(&"route_prefers_local_inference".into())
        );
    }
    policy(&mut input).qualification.as_mut().unwrap().locality = Locality::Balanced;
    assert_eq!(chosen(&fx, &input), "model-a");
    policy(&mut input).qualification.as_mut().unwrap().locality = Locality::PreferLocal;
    input.route.as_mut().unwrap().preferred_harnesses = vec!["codex".into()];
    assert_eq!(chosen(&fx, &input), "model-a");
    input.route.as_mut().unwrap().preferred_harnesses.clear();
    policy(&mut input).required_providers = vec!["fixture-a".into()];
    assert_eq!(chosen(&fx, &input), "model-a");
    policy(&mut input).required_providers.clear();
    // An active owner account preference retains its precedence over locality.
    input.balancing = Some(BalancingSnapshot {
        policy: BalancingPolicy::default(),
        providers: vec![ProviderMeasurement {
            provider: "fixture-a".into(),
            account_reference: input.credentials[0].account_reference.clone(),
            prepaid_credits: Some(PrepaidCreditMeasurement {
                has_credits: true,
                unlimited: false,
                balance: Some(1.0),
                observed_at_ms: input.now_ms,
            }),
            credit_preference_ends_at_ms: Some(input.now_ms + 1000),
            ..Default::default()
        }],
        ..Default::default()
    });
    assert_eq!(chosen(&fx, &input), "model-a");
    input.route = None;
    assert_eq!(chosen(&fx, &input), "model-a");
}

#[test]
fn soft_preference_falls_back_but_local_only_waits_and_rechecks_the_exact_worker() {
    let (fx, mut input) = mixed();
    policy(&mut input).qualification.as_mut().unwrap().risk = Risk::Medium;
    for (unavailable, reason) in [
        ("busy", "swarm_concurrency_limit_reached"),
        ("model", "node_does_not_advertise_magnitude_model"),
        ("delivery", "credential_profile_unregistered"),
        ("cooldown", "provider_cooldown_or_unavailable"),
        ("node", "node_does_not_advertise_opencode_on_ollama"),
    ] {
        let mut changed = input.clone();
        match unavailable {
            "busy" => {
                changed.balancing = Some(BalancingSnapshot {
                    policy: BalancingPolicy::default(),
                    providers: vec![ProviderMeasurement {
                        provider: "ollama".into(),
                        account_reference: changed.credentials[1].account_reference.clone(),
                        provider_limit: Some(1),
                        provider_running: 1,
                        ..Default::default()
                    }],
                    ..Default::default()
                })
            }
            "model" => changed.node.harnesses[0].ollama_models.clear(),
            "delivery" => changed.node.credential_bindings[1].preparation = None,
            "cooldown" => {
                changed.observations[1].state = Availability::QuotaUnavailable;
                changed.observations[1].cooldown_until_ms = 5000;
            }
            _ => {
                changed.node.harnesses.remove(0);
            }
        }
        let out = select(&fx, &changed).unwrap();
        assert_eq!(
            out.resolved.unwrap().choice.model,
            "model-a",
            "{unavailable}"
        );
        assert!(
            out.traces
                .iter()
                .any(|t| { t.provider == "ollama" && t.reason_codes == [reason] }),
            "{unavailable}: {:?}",
            out.traces
        );
        policy(&mut changed)
            .qualification
            .as_mut()
            .unwrap()
            .locality = Locality::LocalOnly;
        let out = select(&fx, &changed).unwrap();
        assert!(out.resolved.is_none(), "{unavailable}");
        assert!(
            out.traces
                .iter()
                .any(|t| t.reason_codes == ["route_requires_local_inference"])
        );
        assert_eq!(chosen(&fx, &input), MAGNITUDE_QWEN4);
    }
}

#[test]
fn missing_scope_and_unapproved_risk_cannot_be_overridden_by_local_availability() {
    let (mut fx, mut input) = mixed();
    fx.intelligence.candidates[1].routing = None;
    let out = select(&fx, &input).unwrap();
    assert_eq!(out.resolved.unwrap().choice.model, "model-a");
    assert!(
        out.traces
            .iter()
            .any(|t| t.reason_codes == ["route_approval_missing"])
    );
    let requirements = policy(&mut input).qualification.as_mut().unwrap();
    requirements.capabilities.push("postgres_17".into());
    let out = select(&fx, &input).unwrap();
    assert_eq!(route_refusal(&out), Some(RouteRefusal::AllExcluded));
    assert!(
        out.traces
            .iter()
            .any(|t| t.reason_codes == ["route_capabilities_not_approved"])
    );
    let requirements = policy(&mut input).qualification.as_mut().unwrap();
    requirements.capabilities.clear();
    requirements.risk = Risk::High;
    let out = select(&fx, &input).unwrap();
    assert_eq!(route_refusal(&out), Some(RouteRefusal::AllExcluded));
    assert!(
        out.traces
            .iter()
            .any(|t| t.reason_codes == ["route_risk_not_approved"])
    );
    // A capability supported only by the remote candidate preserves that route.
    fx.intelligence.candidates[1].routing = Some(RoutingApproval {
        max_risk: "medium".into(),
        capabilities: vec![],
    });
    let requirements = policy(&mut input).qualification.as_mut().unwrap();
    requirements.risk = Risk::Medium;
    requirements.capabilities = vec!["git_history".into()];
    assert_eq!(chosen(&fx, &input), "model-a");
    // Approval in another profile cannot satisfy this level.
    input.project.intelligence_profile = "simple-high".into();
    assert!(select(&fx, &input).is_err());
}

#[test]
fn higher_risk_work_keeps_its_approved_remote_route() {
    let (mut fx, mut input) = mixed();
    fx.intelligence.candidates[0]
        .routing
        .as_mut()
        .unwrap()
        .max_risk = "very_high".into();
    for risk in [Risk::High, Risk::VeryHigh] {
        policy(&mut input).qualification.as_mut().unwrap().risk = risk;
        let out = select(&fx, &input).unwrap();
        assert_eq!(out.resolved.unwrap().choice.model, "model-a");
        assert!(
            out.traces.iter().any(|t| {
                t.harness == "opencode" && t.reason_codes == ["route_risk_not_approved"]
            })
        );
    }
}

#[test]
fn magnitude_is_local_only_when_the_worker_qualifies_the_exact_engine_and_model() {
    let (fx, mut input) = mixed();
    input.node.harnesses[0]
        .template_harness_qualifications
        .remove(OPENCODE_MAGNITUDE);
    assert_eq!(chosen(&fx, &input), "model-a");
    input.node.harnesses[0]
        .template_harness_qualifications
        .insert(
            OPENCODE_MAGNITUDE.into(),
            opencode_magnitude_qualification(),
        );
    assert_eq!(chosen(&fx, &input), MAGNITUDE_QWEN4);
    input.node.harnesses[0].ollama_models.pop();
    assert_eq!(chosen(&fx, &input), "model-a");
}

#[test]
fn qualified_routes_retain_swarm_scoring_and_cannot_widen_its_requirements() {
    let (fx, mut input) = mixed();
    input.balancing = Some(BalancingSnapshot {
        policy: BalancingPolicy {
            usage_weight: 3,
            hard_ceiling_percent: 70,
            stale_after_ms: 2500,
            required_harnesses: vec!["codex".into()],
            ..Default::default()
        },
        ..Default::default()
    });
    let out = select(&fx, &input).unwrap();
    assert_eq!(out.resolved.unwrap().choice.model, "model-a");
    let trace = out.traces[0].balancing.as_ref().unwrap();
    assert_eq!(
        (
            trace.usage_weight,
            trace.hard_ceiling_percent,
            trace.stale_after_ms
        ),
        (3, 70, 2500)
    );
    policy(&mut input).required_harnesses = vec!["opencode".into()];
    assert_eq!(
        route_refusal(&select(&fx, &input).unwrap()),
        Some(RouteRefusal::AllExcluded)
    );
    let global = &mut input.balancing.as_mut().unwrap().policy;
    global.required_harnesses.clear();
    global.required_providers = vec!["fixture-a".into()];
    assert_eq!(
        route_refusal(&select(&fx, &input).unwrap()),
        Some(RouteRefusal::AllExcluded)
    );
    // Legacy routes retain their original explicit balancing behavior.
    policy(&mut input).qualification = None;
    assert_eq!(chosen(&fx, &input), MAGNITUDE_QWEN4);
}

#[test]
fn a_local_provider_name_is_not_proof_of_local_inference() {
    let (mut fx, mut input) = mixed();
    fx.intelligence.candidates.truncate(1);
    fx.intelligence.candidates[0].provider = "ollama".into();
    input.credentials[0].provider = "ollama".into();
    input.observations[0].scope.provider = "ollama".into();
    assert_eq!(chosen(&fx, &input), "model-a");
    policy(&mut input).qualification.as_mut().unwrap().locality = Locality::LocalOnly;
    let out = select(&fx, &input).unwrap();
    assert_eq!(route_refusal(&out), Some(RouteRefusal::AllExcluded));
    assert_eq!(
        out.traces[0].reason_codes,
        ["route_requires_local_inference"]
    );
}

#[test]
fn workspace_and_regular_offers_recheck_the_same_capacity_and_environment() {
    let (fx, mut input) = mixed();
    let blocked = [("ollama".to_string(), "swarm_concurrency_limit_reached")].into();
    for select_offer in [
        select_for_workspace_environment_with_capacity,
        select_for_offer_with_capacity,
    ] {
        let out = select_offer(&fx.launch(), &input, &blocked).unwrap();
        assert_eq!(out.resolved.unwrap().choice.model, "model-a");
        assert!(
            out.traces
                .iter()
                .any(|t| t.reason_codes == ["swarm_concurrency_limit_reached"])
        );
        let available = select_offer(&fx.launch(), &input, &Default::default()).unwrap();
        assert!(available.resolved.unwrap().choice.is_local_ollama());
    }
    input.project.allowed_environments = vec!["other".into()];
    assert!(
        select_for_workspace_environment_with_capacity(&fx.launch(), &input, &blocked)
            .unwrap()
            .resolved
            .is_none()
    );
}

#[test]
fn empty_approval_waits_match_selection_and_clear_for_a_single_approved_row() {
    let (mut fx, mut input) = mixed();
    let q = policy(&mut input).qualification.clone().unwrap();
    for c in &mut fx.intelligence.candidates {
        c.routing.as_mut().unwrap().capabilities.clear();
    }
    assert!(!aq_selection::has_approved_candidate(&fx.launch(), &q));
    assert!(select(&fx, &input).unwrap().resolved.is_none());
    fx.intelligence.candidates[0]
        .routing
        .as_mut()
        .unwrap()
        .capabilities = q.capabilities.clone();
    assert!(aq_selection::has_approved_candidate(&fx.launch(), &q));
    assert_eq!(chosen(&fx, &input), "model-a");
}
