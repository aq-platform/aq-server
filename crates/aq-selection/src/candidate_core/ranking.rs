use super::*;

pub(super) struct EvaluatedRow {
    pub(super) trace: CandidateTrace,
    pub(super) choice: Option<ConcreteChoice>,
    pub(super) revision: u64,
}

pub(super) fn rank(
    mut rows: Vec<EvaluatedRow>,
    route: Option<&RouteLimits>,
    snapshot: Option<&BalancingSnapshot>,
    now: u64,
    unavailable: &std::collections::BTreeMap<String, &'static str>,
) -> Result<CoreOutcome> {
    let default = BalancingPolicy::default();
    let policy = route
        .and_then(|r| r.balancing.as_ref())
        .or_else(|| snapshot.map(|s| &s.policy))
        .unwrap_or(&default);
    ensure(policy.valid(), "invalid routing balancing policy")?;
    for row in &mut rows {
        let measurement = snapshot
            .and_then(|s| {
                s.providers.iter().find(|m| {
                    m.provider == row.trace.provider
                        && row
                            .choice
                            .as_ref()
                            .is_none_or(|c| m.account_reference == c.account_reference)
                })
            })
            .cloned()
            .unwrap_or_else(|| ProviderMeasurement {
                provider: row.trace.provider.clone(),
                account_reference: row
                    .choice
                    .as_ref()
                    .map(|c| c.account_reference.clone())
                    .unwrap_or_default(),
                ..Default::default()
            });
        let trace = measurement.trace(policy, now);
        let required = (policy.required_harnesses.is_empty()
            || policy.required_harnesses.contains(&row.trace.harness))
            && (policy.required_providers.is_empty()
                || policy.required_providers.contains(&row.trace.provider));
        if row.choice.is_some() && !required {
            row.choice = None;
            row.trace.state = CandidateState::PolicyDenied;
            row.trace.reason_codes = vec!["route_excludes_required_composition".into()];
        }
        let busy = trace.provider_headroom == Some(0) || trace.cell_headroom == Some(0);
        let refusal = unavailable
            .get(&row.trace.provider)
            .copied()
            .or(busy.then_some("swarm_concurrency_limit_reached"));
        if row.choice.is_some()
            && let Some(reason) = refusal
        {
            row.choice = None;
            row.trace.state = CandidateState::Unavailable;
            row.trace.reason_codes = vec![reason.into()];
        }
        row.trace.balancing = Some(trace);
    }
    // Normalize across accounts, not model/harness rows: fanout gives no extra weight.
    let mut rates = std::collections::BTreeMap::new();
    for row in rows.iter().filter(|r| r.choice.is_some()) {
        let t = row.trace.balancing.as_ref().unwrap();
        if let Some(rate) = t.remaining_percent_per_hour {
            rates.insert(
                (&t.measurement.provider, &t.measurement.account_reference),
                rate,
            );
        }
    }
    let mean = if rates.is_empty() {
        1.0
    } else {
        rates.values().sum::<f64>() / rates.len() as f64
    }
    .max(f64::MIN_POSITIVE);
    for row in &mut rows {
        let t = row.trace.balancing.as_mut().unwrap();
        let fraction = |free: Option<u32>, limit: Option<u32>| {
            free.zip(limit)
                .map_or(1.0, |(f, l)| f64::from(f) / f64::from(l.max(1)))
        };
        let availability = fraction(t.provider_headroom, t.measurement.provider_limit)
            .min(fraction(t.cell_headroom, t.measurement.cell_limit));
        let weight = f64::from(policy.availability_weight + policy.usage_weight);
        let weighted = match t.remaining_percent_per_hour {
            Some(rate) => {
                (f64::from(policy.availability_weight) * availability
                    + f64::from(policy.usage_weight) * rate / mean)
                    / weight
            }
            None => availability,
        };
        t.score = weighted / (f64::from(t.measurement.provider_running) + 1.0);
    }
    let preferred = route.map_or(&[][..], |r| r.preferred_harnesses.as_slice());
    let harness_order = |row: &EvaluatedRow| {
        preferred
            .iter()
            .position(|harness| harness == &row.trace.harness)
            .unwrap_or(preferred.len())
    };
    rows.sort_by(|a, b| {
        let at = a.trace.balancing.as_ref().unwrap();
        let bt = b.trace.balancing.as_ref().unwrap();
        // Capacity, requirements and cooldowns already removed the refused choices.
        at.over_hard_ceiling
            .cmp(&bt.over_hard_ceiling)
            .then_with(|| harness_order(a).cmp(&harness_order(b)))
            .then_with(|| bt.credit_preferred().cmp(&at.credit_preferred()))
            .then_with(|| bt.score.total_cmp(&at.score))
        // Stable profile/harness order breaks exact ties deterministically.
    });
    let selected = rows.iter_mut().enumerate().find_map(|(index, row)| {
        row.choice
            .take()
            .map(|choice| (choice, row.revision, index))
    });
    Ok(CoreOutcome {
        reason_codes: if selected.is_none() {
            vec!["no_eligible_candidate".into()]
        } else {
            vec![]
        },
        selected,
        traces: rows.into_iter().map(|r| r.trace).collect(),
    })
}
