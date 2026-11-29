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
    });
    (fx, input)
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
