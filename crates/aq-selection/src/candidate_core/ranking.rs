use super::*;

pub(super) struct EvaluatedRow {
    pub(super) trace: CandidateTrace,
    pub(super) choice: Option<ConcreteChoice>,
    pub(super) revision: u64,
}

pub(super) fn rank(
    mut rows: Vec<EvaluatedRow>,
    input: &CoreInputs<'_>,
    unavailable: &std::collections::BTreeMap<String, &'static str>,
) -> Result<CoreOutcome> {
    let default = BalancingPolicy::default();
    let policy = input.balancing_policy().unwrap_or(&default);
    let route = input.route;
    let snapshot = input.balancing;
    let now = input.now_ms;
    // Task qualification adds to the owner's requirements. Empty or
    // disjoint lists must never widen the installation allowlist.
    let installation = snapshot
        .filter(|_| policy.qualification.is_some())
        .map(|s| &s.policy);
    let scoring = installation
        .filter(|_| policy.uses_default_scoring())
        .unwrap_or(policy);
    let locality = policy.qualification.as_ref().map(|q| q.locality);
    let prefer_local = policy.qualification.as_ref().is_some_and(|q| {
        // The route assessment opts narrow, tested work into local preference.
        // Candidate approval still bounds its risk and capabilities before ranking.
        q.risk <= aq_routing::Risk::Medium && q.locality == aq_routing::Locality::PreferLocal
    });
    let local = |row: &EvaluatedRow| {
        prefer_local
            && row
                .choice
                .as_ref()
                .is_some_and(ConcreteChoice::is_local_ollama)
    };
    ensure(
        policy.valid() && scoring.valid(),
        "invalid routing balancing policy",
    )?;
    for row in &mut rows {
        let provider = crate::antigravity_quota::limit_provider(
            &row.trace.provider,
            &row.trace.harness,
            &row.trace.model,
        );
        let measurement = snapshot
            .and_then(|s| {
                s.providers.iter().find(|m| {
                    m.provider == provider
                        && row
                            .choice
                            .as_ref()
                            .is_none_or(|c| m.account_reference == c.account_reference)
                })
            })
            .cloned()
            .unwrap_or_else(|| ProviderMeasurement {
                provider: provider.into(),
                account_reference: row
                    .choice
                    .as_ref()
                    .map(|c| c.account_reference.clone())
                    .unwrap_or_default(),
                ..Default::default()
            });
        let mut trace = measurement.trace(scoring, now);
        trace.result_quality = snapshot
            .zip(row.choice.as_ref())
            .and_then(|(s, choice)| s.result_quality.iter().find(|q| q.matches(choice)))
            .cloned();
        let permits =
            |p: &BalancingPolicy| p.allows_composition(&row.trace.harness, &row.trace.provider);
        let required = permits(policy) && installation.is_none_or(permits);
        if row.choice.is_some() && !required {
            row.choice = None;
            row.trace.state = CandidateState::PolicyDenied;
            row.trace.reason_codes = vec!["route_excludes_required_composition".into()];
        }
        // Only a resolved composition has passed the authenticated worker's
        // exact model, endpoint delivery, placement and qualification checks.
        if locality == Some(aq_routing::Locality::LocalOnly)
            && row.choice.as_ref().is_some_and(|c| !c.is_local_ollama())
        {
            row.choice = None;
            row.trace.state = CandidateState::PolicyDenied;
            row.trace.reason_codes = vec!["route_requires_local_inference".into()];
        }
        let busy = trace.provider_headroom == Some(0) || trace.cell_headroom == Some(0);
        let refusal = unavailable
            .get(provider)
            .copied()
            .or(busy.then_some("swarm_concurrency_limit_reached"));
        if row.choice.is_some()
            && let Some(reason) = refusal
        {
            row.choice = None;
            row.trace.state = CandidateState::Unavailable;
            row.trace.reason_codes = vec![reason.into()];
        }
        if local(row) {
            row.trace
                .reason_codes
                .push("route_prefers_local_inference".into());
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
        let weight = f64::from(scoring.availability_weight + scoring.usage_weight);
        let weighted = match t.remaining_percent_per_hour {
            Some(rate) => {
                (f64::from(scoring.availability_weight) * availability
                    + f64::from(scoring.usage_weight) * rate / mean)
                    / weight
            }
            None => availability,
        };
        let partial_rate = t
            .result_quality
            .as_ref()
            .map_or(0.0, ResultQuality::partial_rate);
        t.score =
            weighted / ((f64::from(t.measurement.provider_running) + 1.0) * (1.0 + partial_rate));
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
            .then_with(|| local(b).cmp(&local(a)))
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
