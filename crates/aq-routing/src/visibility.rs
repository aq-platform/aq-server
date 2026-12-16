//! Read-only route details. Keep the full decision (credentials, launch
//! texts, task context and measurements) out of the owner response.
use crate::{CompactRoute, ProviderIntent, StoredRoute, preferred_harnesses};
use serde_json::{Value, json};

fn requirements(view: &mut Value, route: &CompactRoute) {
    let policy = route.limits().balancing.unwrap_or_default();
    view["required_harnesses"] = json!(policy.required_harnesses);
    view["required_providers"] = json!(policy.required_providers);
}

pub fn history_item(item: &StoredRoute) -> Value {
    let route = item.route.as_ref().map(|route| {
        let mut view = json!(route);
        view["provider_intent"] = json!(ProviderIntent::Any);
        view["prefer_providers"] = json!(route.providers);
        view["prefer_harnesses"] = json!(preferred_harnesses(&route.prefer, &route.harnesses));
        if let Ok(mut compact) = route.compact(item.sequence) {
            // Compacting a *new* write resets intent. Historical Pinned
            // records predate owner limits and must retain their semantics.
            compact.i = route.provider_intent;
            requirements(&mut view, &compact);
        }
        view
    });
    json!({"sequence":item.sequence,"at_ms":item.at_ms,"route":route})
}

pub fn compact(route: &CompactRoute) -> Value {
    let mut view = json!({"sequence":route.n,"class":route.c,"harnesses":route.h,"providers":route.p,"prefer":route.pf,
        "prefer_providers":route.p,"prefer_harnesses":route.preferred_harnesses(),
        "lane":route.l,"provider_intent":ProviderIntent::Any,"source":route.s,"policy_digest":route.d});
    if let Some(balancing) = &route.balancing {
        view["balancing"] = json!(balancing);
    }
    requirements(&mut view, route);
    view
}

type Candidate<'a> = (&'a str, &'a str, &'a str);

fn identity(value: &Value) -> Option<Candidate<'_>> {
    Some((
        value["harness"].as_str()?,
        value["provider"].as_str()?,
        value["model"].as_str()?,
    ))
}

fn exclusion(trace: &Value) -> &'static str {
    // Never interpolate arbitrary reason codes, account names or observations.
    match trace["reason_codes"][0].as_str() {
        Some("route_approval_missing") => "Not approved for this route.",
        Some("route_risk_not_approved") => "Not approved for this risk level.",
        Some("route_capabilities_not_approved" | "required_capability_unsupported") => {
            "Missing a required capability."
        }
        Some("route_requires_local_inference") => "Local inference is required.",
        Some("route_excludes_required_composition") => {
            "Outside the required harness or provider list."
        }
        Some("swarm_concurrency_limit_reached") => "All matching slots were busy.",
        Some("antigravity_weekly_quota_exhausted") => "Weekly quota exhausted.",
        Some("antigravity_five_hour_quota_exhausted") => "Five-hour quota exhausted.",
        Some("provider_cooldown_or_unavailable") => "Provider cooling down or unavailable.",
        Some("provider_authentication_failed") => "Provider authentication failed.",
        Some("node_does_not_advertise_opencode_on_ollama") => {
            "This worker did not offer OpenCode with Ollama."
        }
        Some("node_does_not_advertise_opencode_on_openai") => {
            "This worker did not offer OpenCode with OpenAI."
        }
        Some(
            "node_does_not_advertise_ollama_model" | "node_does_not_advertise_magnitude_model",
        ) => "This worker did not offer this local model.",
        Some("compatible_installed_composition_unavailable") => "No compatible harness installed.",
        Some("harness_model_unsupported" | "provider_model_unsupported") => "Model unsupported.",
        Some("provider_removed") => "Provider disabled.",
        Some("model_or_reasoning_unsupported") => "Model or reasoning level unsupported.",
        _ => match trace["state"].as_str() {
            Some("missing_credentials") => "Required credentials unavailable.",
            Some("unsupported") => "Unsupported on this worker.",
            Some("policy_denied") => "Excluded by policy.",
            Some("stale_unknown") => "No fresh availability report.",
            _ => "Unavailable at selection time.",
        },
    }
}

/// Project the immutable selection sealed to one attempt. A composition
/// may have several credential paths. Do not claim it was excluded when
/// another path for the same model, provider and harness was eligible.
pub fn selection(sequence: u64, attempt: &str, sealed: &Value) -> Option<Value> {
    let choice = identity(&sealed["choice"])?;
    let choice_id = sealed["choice"]["candidate_id"].as_str()?;
    let traces = sealed["traces"].as_array()?;
    let mut eligible = std::collections::HashSet::from([choice]);
    let mut local = false;
    for trace in traces.iter().filter(|t| t["state"] == "eligible") {
        let key = identity(trace)?;
        eligible.insert(key);
        if key == choice
            && trace["candidate_id"] == choice_id
            && trace["reason_codes"]
                .as_array()?
                .iter()
                .any(|c| c == "route_prefers_local_inference")
        {
            local = true;
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut excluded = Vec::new();
    for trace in traces {
        let key @ (harness, provider, model) = identity(trace)?;
        let reason = exclusion(trace);
        if !eligible.contains(&key) && seen.insert((key, reason)) {
            excluded
                .push(json!({"harness":harness,"provider":provider,"model":model,"reason":reason}));
        }
    }
    let reason = if local {
        "Eligible local inference was preferred for this route."
    } else if eligible.len() == 1 {
        "Only eligible choice for this route on the selected worker."
    } else {
        "Ranked first among eligible choices for this route."
    };
    Some(
        json!({"route_sequence": sequence,"attempt_id":attempt,"at_ms":sealed["selected_at_ms"].as_u64()?,
        "selected":{"harness":choice.0,"provider":choice.1,"model":choice.2},"reason":reason,"excluded":excluded}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Route, RouteLimits};

    #[test]
    fn preserves_legacy_digest_shape_and_seals_the_new_sequence() {
        let old = r#"{"harnesses":["codex"],"providers":[],"prefer":[],"pinned":false}"#;
        let replay: RouteLimits = serde_json::from_str(old).unwrap();
        assert_eq!(serde_json::to_string(&replay).unwrap(), old);
        let route: Route = serde_json::from_value(
            json!({"class":"standard-high","source":"owner","provider_intent":"any",
            "harnesses":["opencode"],"providers":["ollama"],"prefer":[],"reasons":[],
            "balancing":{"required_providers":["alternate"]}}),
        )
        .unwrap();
        let current = route.compact(10).unwrap();
        assert_eq!(current.limits().sequence, Some(10));
        let view = compact(&current);
        assert_eq!(view["required_harnesses"], json!(["opencode"]));
        assert_eq!(view["required_providers"], json!(["alternate"]));
        let mut legacy = route;
        legacy.provider_intent = ProviderIntent::Pinned;
        legacy.balancing = None;
        let item = history_item(&StoredRoute {
            sequence: 7,
            route: Some(legacy),
            at_ms: 12,
        });
        assert_eq!(item["route"]["required_harnesses"], json!([]));
        assert_eq!(item["route"]["required_providers"], json!([]));
    }

    #[test]
    fn reports_reasons_without_accounts_or_rejected_credential_paths_for_eligible_choices() {
        let choice = json!({"provider":"ollama","harness":"opencode","model":"approved","candidate_id":"private-choice","account_reference":"SECRET"});
        let mut preferred = choice.clone();
        preferred["state"] = json!("eligible");
        preferred["reason_codes"] = json!(["candidate_evaluated", "route_prefers_local_inference"]);
        let mut sibling = preferred.clone();
        sibling["state"] = json!("missing_credentials");
        let denied = json!({"provider":"other","harness":"other","model":"remote","state":"policy_denied",
            "reason_codes":["route_requires_local_inference"], "credential_profile":"SECRET"});
        let unknown = json!({"provider":"third","harness":"another","model":"restricted","state":"unsupported",
            "reason_codes":["SECRET"]});
        let exhausted = json!({"provider":"google","harness":"antigravity","model":"example","state":"unavailable",
            "reason_codes":["antigravity_weekly_quota_exhausted"]});
        let sealed = json!({"choice":choice,"traces":[denied,preferred,sibling,denied,unknown,exhausted],"selected_at_ms":999});
        let view = selection(4, "attempt", &sealed).unwrap();
        assert_eq!(
            view["reason"],
            "Eligible local inference was preferred for this route."
        );
        assert!(!view.to_string().contains("SECRET"));
        assert_eq!(view["excluded"].as_array().unwrap().len(), 3);
        assert_eq!(
            view["excluded"][0]["reason"],
            "Local inference is required."
        );
        assert_eq!(view["excluded"][1]["reason"], "Unsupported on this worker.");
        assert_eq!(view["excluded"][2]["reason"], "Weekly quota exhausted.");
    }
}
