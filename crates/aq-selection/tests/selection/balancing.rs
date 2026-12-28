use super::*;
fn measured() -> (Fx, SelectionInputs) {
    let (fx, mut input) = fixture();
    input.balancing = Some(BalancingSnapshot {
        policy: BalancingPolicy::default(),
        providers: input
            .credentials
            .iter()
            .map(|c| ProviderMeasurement {
                provider: c.provider.clone(),
                account_reference: c.account_reference.clone(),
                provider_limit: Some(100),
                cell_limit: Some(100),
                usage: Some(UsageMeasurement {
                    window_id: "preferred".into(),
                    used_percent: 50.0,
                    observed_at_ms: input.now_ms,
                    resets_at_ms: input.now_ms + 3_600_000,
                }),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    });
    (fx, input)
}

#[test]
fn partial_success_reviews_reduce_the_exact_compositions_score() {
    let (fx, mut input) = measured();
    let original = select(&fx, &input).unwrap();
    let first = original.resolved.unwrap().choice;
    input.balancing.as_mut().unwrap().result_quality = vec![ResultQuality {
        provider: first.provider.clone(),
        harness: first.harness,
        model: first.model,
        native_reasoning: first.native_reasoning,
        reviewed: 4,
        partial: 2,
    }];
    let revised = select(&fx, &input).unwrap();
    assert_ne!(revised.resolved.unwrap().choice.provider, first.provider);
    let previous = revised
        .traces
        .iter()
        .find_map(|trace| {
            trace
                .balancing
                .as_ref()
                .filter(|b| b.result_quality.is_some())
        })
        .unwrap();
    assert_eq!(previous.score, 2.0 / 3.0);
    let evidence = previous.result_quality.as_ref().unwrap();
    assert_eq!((evidence.reviewed, evidence.partial), (4, 2));
}
fn launch(fx: &Fx, input: &mut SelectionInputs) -> usize {
    let outcome = select(fx, input).unwrap();
    let choice = outcome.resolved.unwrap().choice;
    let providers = &mut input.balancing.as_mut().unwrap().providers;
    let index = providers
        .iter()
        .position(|p| p.provider == choice.provider)
        .unwrap();
    providers[index].provider_running += 1;
    providers[index].cell_running += 1;
    index
}
#[test]
fn equal_usage_and_headroom_alternate_concurrent_launches() {
    let (fx, mut input) = measured();
    assert_eq!(
        (0..8).map(|_| launch(&fx, &mut input)).collect::<Vec<_>>(),
        [0, 1, 0, 1, 0, 1, 0, 1]
    );
}
#[test]
fn remaining_budget_per_hour_gets_proportionally_more_work() {
    let (fx, mut input) = measured();
    let snapshot = input.balancing.as_mut().unwrap();
    snapshot.policy.availability_weight = 0;
    // Same remaining percent, but provider A resets three times sooner.
    snapshot.providers[1].usage.as_mut().unwrap().resets_at_ms = input.now_ms + 10_800_000;
    let mut counts = [0; 2];
    for _ in 0..40 {
        counts[launch(&fx, &mut input)] += 1;
    }
    assert_eq!(counts, [30, 10]);
}
#[test]
fn stale_unknown_and_expired_usage_rank_by_availability_only() {
    let (fx, mut input) = measured();
    let now = input.now_ms;
    let snapshot = input.balancing.as_mut().unwrap();
    snapshot.policy.stale_after_ms = 1;
    snapshot.providers[0].usage.as_mut().unwrap().observed_at_ms = now - 2;
    snapshot.providers[0].provider_running = 2;
    snapshot.providers[1].usage = None;
    let outcome = select(&fx, &input).unwrap();
    assert_eq!(outcome.resolved.unwrap().choice.provider, "fixture-b");
    assert!(
        outcome
            .traces
            .iter()
            .all(|t| !t.balancing.as_ref().unwrap().usage_fresh)
    );
    input.balancing.as_mut().unwrap().providers[0]
        .usage
        .as_mut()
        .unwrap()
        .resets_at_ms = now;
    assert_eq!(
        select(&fx, &input)
            .unwrap()
            .resolved
            .unwrap()
            .choice
            .provider,
        "fixture-b"
    );
}
#[test]
fn ceiling_is_last_resort_and_full_cells_are_never_selected() {
    let (fx, mut input) = measured();
    input.balancing.as_mut().unwrap().providers[0]
        .usage
        .as_mut()
        .unwrap()
        .used_percent = 96.;
    assert_eq!(
        select(&fx, &input)
            .unwrap()
            .resolved
            .unwrap()
            .choice
            .provider,
        "fixture-b"
    );
    input.balancing.as_mut().unwrap().providers[1].cell_running = 100;
    assert_eq!(
        select(&fx, &input)
            .unwrap()
            .resolved
            .unwrap()
            .choice
            .provider,
        "fixture-a"
    );
    input.balancing.as_mut().unwrap().providers[0].provider_running = 100;
    assert!(select(&fx, &input).unwrap().resolved.is_none());
}
#[test]
fn required_harness_overrides_a_better_score_but_never_capacity() {
    let (fx, mut input) = measured();
    input.balancing.as_mut().unwrap().providers[0].provider_running = 90;
    input.route = Some(RouteLimits {
        balancing: Some(BalancingPolicy {
            required_harnesses: vec!["codex".into()],
            ..Default::default()
        }),
        ..Default::default()
    });
    assert_eq!(
        select(&fx, &input)
            .unwrap()
            .resolved
            .unwrap()
            .choice
            .harness,
        "codex"
    );
    input.balancing.as_mut().unwrap().providers[0].cell_running = 100;
    assert!(select(&fx, &input).unwrap().resolved.is_none());
}
#[test]
fn ties_and_scores_are_reproducible_and_trace_records_inputs() {
    let (fx, input) = measured();
    let first = select(&fx, &input).unwrap();
    let mut shuffled = input.clone();
    shuffled.balancing.as_mut().unwrap().providers.reverse();
    let second = select(&fx, &shuffled).unwrap();
    assert_eq!(
        first.resolved.unwrap().choice.candidate_id,
        second.resolved.unwrap().choice.candidate_id
    );
    for trace in first.traces {
        let score = trace.balancing.unwrap();
        assert_eq!(score.provider_headroom, Some(100));
        assert_eq!(score.cell_headroom, Some(100));
        assert_eq!(score.remaining_percent_per_hour, Some(50.));
        assert_eq!(score.score, 1.);
        assert!(score.measurement.usage.is_some());
    }
}
/// Owner credit preference on the Codex account (`fixture-a`, harness `codex`)
/// with the other provider otherwise eligible and below its ceiling.
fn credit_preferred(
    used_percent: f64,
    credits: Option<PrepaidCreditMeasurement>,
) -> (Fx, SelectionInputs) {
    let (fx, mut input) = measured();
    let now = input.now_ms;
    let codex = &mut input.balancing.as_mut().unwrap().providers[0];
    codex.usage.as_mut().unwrap().used_percent = used_percent;
    codex.prepaid_credits = credits;
    codex.credit_preference_ends_at_ms = Some(now + 10_000);
    (fx, input)
}
fn credits(balance: Option<f64>, observed_at_ms: u64) -> PrepaidCreditMeasurement {
    PrepaidCreditMeasurement {
        has_credits: balance.is_some_and(|b| b > 0.),
        unlimited: false,
        balance,
        observed_at_ms,
    }
}
fn chosen(fx: &Fx, input: &SelectionInputs) -> (String, Option<CreditPreferenceState>) {
    let outcome = select(fx, input).unwrap();
    let codex = outcome
        .traces
        .iter()
        .find(|t| t.provider == "fixture-a")
        .and_then(|t| t.balancing.as_ref()?.credit_preference.as_ref())
        .map(|c| c.state);
    (outcome.resolved.unwrap().choice.provider, codex)
}
#[test]
fn positive_credits_keep_codex_preferred_at_and_past_the_included_limit() {
    for used in [95., 100.] {
        let (fx, input) = measured();
        let mut plain = input.clone();
        plain.balancing.as_mut().unwrap().providers[0]
            .usage
            .as_mut()
            .unwrap()
            .used_percent = used;
        assert_eq!(
            chosen(&fx, &plain),
            ("fixture-b".into(), None),
            "{used}% without a preference"
        );
        let (fx, input) = credit_preferred(used, Some(credits(Some(12.5), input.now_ms)));
        let outcome = select(&fx, &input).unwrap();
        let resolved = outcome.resolved.unwrap();
        assert_eq!(resolved.choice.provider, "fixture-a", "{used}%");
        assert_eq!(resolved.choice.harness, "codex");
        let trace = outcome.traces[0].balancing.as_ref().unwrap();
        assert!(!trace.over_hard_ceiling);
        assert_eq!(
            trace.credit_preference.as_ref().unwrap().state,
            CreditPreferenceState::Active
        );
        // Included-window telemetry stays as reported.
        assert_eq!(trace.measurement.usage.as_ref().unwrap().used_percent, used);
        assert_eq!(trace.remaining_percent_per_hour, Some((100. - used) * 1.0));
        // The decision lasts only while the balance is fresh and the policy runs.
        assert!(resolved.expires_at_ms <= input.now_ms + trace.stale_after_ms);
        let mut unlimited = input.clone();
        let c = unlimited.balancing.as_mut().unwrap().providers[0]
            .prepaid_credits
            .as_mut()
            .unwrap();
        (c.unlimited, c.has_credits, c.balance) = (true, false, None);
        assert_eq!(chosen(&fx, &unlimited).0, "fixture-a");
    }
}
#[test]
fn zero_stale_missing_balances_and_expired_policy_restore_normal_balancing() {
    for used in [95., 100.] {
        let (fx, input) = credit_preferred(used, None);
        let now = input.now_ms;
        let cases = [
            (
                Some(credits(Some(0.), now)),
                now,
                CreditPreferenceState::BalanceExhausted,
            ),
            (
                Some(credits(None, now)),
                now,
                CreditPreferenceState::BalanceExhausted,
            ),
            (
                Some(PrepaidCreditMeasurement {
                    has_credits: true,
                    ..credits(None, now)
                }),
                now,
                CreditPreferenceState::BalanceMissing,
            ),
            (None, now, CreditPreferenceState::BalanceMissing),
            (
                Some(credits(Some(5.), now - 1_000)),
                now,
                CreditPreferenceState::BalanceStale,
            ),
            (
                Some(credits(Some(5.), now + 1)),
                now,
                CreditPreferenceState::BalanceStale,
            ),
            (
                Some(credits(Some(5.), now + 3_000)),
                now + 3_000,
                CreditPreferenceState::PolicyExpired,
            ),
        ];
        for (credit, at, state) in cases {
            let mut case = input.clone();
            case.now_ms = at;
            case.balancing.as_mut().unwrap().policy.stale_after_ms = 1_000;
            let codex = &mut case.balancing.as_mut().unwrap().providers[0];
            codex.prepaid_credits = credit;
            if at != now {
                codex.credit_preference_ends_at_ms = Some(at);
                // Keep the included window fresh at the later time.
                let u = codex.usage.as_mut().unwrap();
                u.observed_at_ms = at;
                u.resets_at_ms = at + 3_600_000;
            }
            assert_eq!(
                chosen(&fx, &case),
                ("fixture-b".into(), Some(state)),
                "{used}% {state:?}"
            );
        }
    }
}
#[test]
fn provider_rejection_switches_away_and_codex_returns_after_cooldown_until_policy_end() {
    let (fx, mut input) = credit_preferred(100., None);
    let now = input.now_ms;
    input.balancing.as_mut().unwrap().providers[0].prepaid_credits = Some(credits(Some(3.), now));
    assert_eq!(chosen(&fx, &input).0, "fixture-a");
    // Actual exhaustion: the provider refused the account and a cooldown applies.
    let mut rejected = input.observations[0].clone();
    rejected.observation_id = Uuid::from_u128(9301);
    rejected.sequence = 2;
    rejected.state = Availability::QuotaUnavailable;
    rejected.received_at_ms = now - 10;
    rejected.expires_at_ms = now + 7_000;
    rejected.cooldown_until_ms = now + 2_000;
    input.observations.push(rejected);
    let outcome = select(&fx, &input).unwrap();
    assert_eq!(outcome.resolved.unwrap().choice.provider, "fixture-b");
    assert_eq!(outcome.traces[0].state, CandidateState::Unavailable);
    // Recovery: after the cooldown the provider reports the account available.
    let later = now + 2_500;
    let mut recovered = input.observations[0].clone();
    recovered.observation_id = Uuid::from_u128(9302);
    recovered.sequence = 3;
    recovered.received_at_ms = later;
    recovered.expires_at_ms = later + 5_000;
    input.observations.push(recovered);
    input.now_ms = later;
    let snapshot = input.balancing.as_mut().unwrap();
    for p in &mut snapshot.providers {
        let u = p.usage.as_mut().unwrap();
        u.observed_at_ms = later;
        u.resets_at_ms = later + 3_600_000;
    }
    snapshot.providers[0].prepaid_credits = Some(credits(Some(3.), later));
    let still_cooling = {
        let mut c = input.clone();
        c.now_ms = now + 1_000;
        c.observations.pop();
        for p in &mut c.balancing.as_mut().unwrap().providers {
            p.usage.as_mut().unwrap().observed_at_ms = c.now_ms;
        }
        c.balancing.as_mut().unwrap().providers[0].prepaid_credits =
            Some(credits(Some(3.), c.now_ms));
        chosen(&fx, &c).0
    };
    assert_eq!(still_cooling, "fixture-b");
    let resolved = select(&fx, &input).unwrap().resolved.unwrap();
    assert_eq!(resolved.choice.provider, "fixture-a");
    assert!(
        resolved.expires_at_ms <= now + 10_000,
        "bounded by the policy end"
    );
    // Policy end restores normal balancing even with credits left.
    let mut ended = input.clone();
    ended.balancing.as_mut().unwrap().providers[0].credit_preference_ends_at_ms = Some(later);
    assert_eq!(
        chosen(&fx, &ended),
        (
            "fixture-b".into(),
            Some(CreditPreferenceState::PolicyExpired)
        )
    );
}
#[test]
fn credit_preference_never_bypasses_concurrency_or_required_composition() {
    let (fx, mut input) = credit_preferred(100., None);
    let now = input.now_ms;
    input.balancing.as_mut().unwrap().providers[0].prepaid_credits = Some(credits(Some(3.), now));
    let mut full = input.clone();
    full.balancing.as_mut().unwrap().providers[0].provider_running = 100;
    assert_eq!(chosen(&fx, &full).0, "fixture-b");
    input.route = Some(RouteLimits {
        balancing: Some(BalancingPolicy {
            required_harnesses: vec!["gemini".into()],
            ..Default::default()
        }),
        ..Default::default()
    });
    assert_eq!(chosen(&fx, &input).0, "fixture-b");
    // Another account of the same provider is not covered by the preference.
    let (fx, mut other) = credit_preferred(100., Some(credits(Some(3.), now)));
    let providers = &mut other.balancing.as_mut().unwrap().providers;
    let mut another = providers[0].clone();
    another.account_reference = "another-account".into();
    providers[0].credit_preference_ends_at_ms = None;
    providers.push(another);
    assert_eq!(chosen(&fx, &other), ("fixture-b".into(), None));
}
