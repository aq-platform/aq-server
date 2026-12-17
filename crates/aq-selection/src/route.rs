//! Retained route refusal codes. Legacy preference lists no longer order selection.

/// Refusals that can appear in retained decisions from older releases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteRefusal {
    /// The pinned provider cannot serve and the route refuses fallback.
    ProviderPinned,
    /// The route excludes every candidate.
    AllExcluded,
}

/// The route reason an unresolved selection was refused for, read from its outcome code
/// and the reasons recorded on its candidate rows.
pub fn route_refusal(outcome: &crate::SelectionOutcome) -> Option<RouteRefusal> {
    if outcome.resolved.is_some() {
        return None;
    }
    if outcome
        .reason_codes
        .iter()
        .any(|c| c == "route_provider_pinned")
    {
        return Some(RouteRefusal::ProviderPinned);
    }
    let excluded = |t: &crate::CandidateTrace| {
        t.state == crate::CandidateState::PolicyDenied
            && t.reason_codes.first().is_some_and(|r| {
                r.starts_with("route_excludes_")
                    || matches!(
                        r.as_str(),
                        "route_approval_missing"
                            | "route_risk_not_approved"
                            | "route_capabilities_not_approved"
                            | "route_requires_local_inference"
                    )
            })
    };
    (!outcome.traces.is_empty() && outcome.traces.iter().all(excluded))
        .then_some(RouteRefusal::AllExcluded)
}
