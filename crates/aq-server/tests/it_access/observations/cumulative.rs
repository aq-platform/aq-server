use super::*;
use aq_accounting::reconcile::{self, Baseline, Decision, UnresolvedReason};

fn sample(s: &OwnerSource, sequence: u64, input: u64) -> ObservationRecord {
    let mut body = event(s, sequence, input).body;
    if let ObservationKind::Usage { usage } = &mut body.kind {
        usage.call.model = text("gpt-5-codex");
        usage.call.native_call_id = text(&format!("call-{sequence}"));
        usage.basis = CounterBasis::Cumulative {
            counter_id: text("codex-total:native-key"),
            counter_generation: 1,
        };
        usage.counters.output = Counter::Known { value: input / 2 };
    }
    ObservationRecord::seal(Uuid::new_v4(), body).unwrap()
}

async fn retain(f: &Fixture, s: &OwnerSource, sample: &ObservationRecord, input: u64) -> Baseline {
    let mut counters = aq_accounting::zeros();
    counters.input = Counter::Known { value: input };
    counters.output = Counter::Known { value: input / 2 };
    let baseline = Baseline {
        counter_key: reconcile::key(sample, &s.policy).unwrap(),
        reference: artifact("owner-verified-counter-history", b"synthetic-test-evidence"),
        counters,
    };
    let pool = f.db.pool().await;
    let mut tx = pool.begin().await.unwrap();
    aq_observation_ledger::register_verified_baseline(&mut tx, &baseline)
        .await
        .unwrap();
    // The owner can repeat identical registration, but cannot rewrite history.
    aq_observation_ledger::register_verified_baseline(&mut tx, &baseline)
        .await
        .unwrap();
    let mut changed = baseline.clone();
    changed.reference = artifact("different-evidence", b"different");
    assert!(
        aq_observation_ledger::register_verified_baseline(&mut tx, &changed)
            .await
            .is_err()
    );
    tx.commit().await.unwrap();
    for statement in [
        "UPDATE observation_counter_baselines SET baseline=baseline WHERE counter_key=$1",
        "DELETE FROM observation_counter_baselines WHERE counter_key=$1",
    ] {
        assert!(
            sqlx::query(statement)
                .bind(baseline.counter_key.as_str())
                .execute(&pool)
                .await
                .is_err()
        );
    }
    baseline
}

async fn decisions(f: &Fixture) -> Vec<Decision> {
    let rows: Vec<Value> =
        sqlx::query_scalar("SELECT decision FROM observation_events ORDER BY sequence")
            .fetch_all(&f.db.pool().await)
            .await
            .unwrap();
    rows.into_iter()
        .map(|v| serde_json::from_value(v).unwrap())
        .collect()
}

#[tokio::test]
async fn verified_fresh_and_resumed_codex_totals_replace_previous_contributions() {
    for initial in [0, 40] {
        let (f, s) = setup().await;
        let first = sample(&s, 1, 100);
        let baseline = retain(&f, &s, &first, initial).await;
        let p = packet(&f, vec![first, sample(&s, 2, 180)]);
        // Normal ingestion owns sequence and call locks, including exact races.
        let (a, b) = tokio::join!(
            observations::ingest(&f.state, f.node.node_id, &p),
            observations::ingest(&f.state, f.node.node_id, &p)
        );
        assert_eq!(a.unwrap(), b.unwrap());
        let next = packet(&f, vec![sample(&s, 3, 180), sample(&s, 4, 240)]);
        observations::ingest(&f.state, f.node.node_id, &next)
            .await
            .unwrap();
        let rows = decisions(&f).await;
        assert!(matches!(rows[2], Decision::NoCharge { .. }));
        let mut accounted = [0_i64; 5];
        let mut previous = None;
        for row in rows {
            if let Decision::Append {
                fact,
                supersedes,
                previous_contribution,
            } = row
            {
                assert_eq!(fact.baseline.as_ref(), Some(&baseline));
                assert_eq!(fact.usage.call.model.as_str(), "gpt-5-codex");
                assert_eq!(supersedes, previous);
                for (i, category) in aq_accounting::Category::ALL.into_iter().enumerate() {
                    let Counter::Known { value } = category.get(&fact.contribution) else {
                        panic!("known sample");
                    };
                    let old = previous_contribution
                        .as_ref()
                        .map(|c| match category.get(c) {
                            Counter::Known { value } => *value,
                            _ => panic!("known previous contribution"),
                        })
                        .unwrap_or(0);
                    accounted[i] += *value as i64 - old as i64;
                }
                previous = Some(fact.event);
            }
        }
        let expected = [240 - initial, 120 - initial / 2, 0, 0, 0];
        assert_eq!(accounted, expected.map(|v| v as i64));
        let p = projection(&f, &s).await;
        assert_eq!(p.known_subtotals, expected);
        assert_eq!(p.canonical_calls, 1);
        assert_eq!(p.unresolved_events, 0);
        let attempt: Value = sqlx::query_scalar(
            "SELECT projection FROM observation_attempt_projections WHERE attempt_id=$1",
        )
        .bind(s.binding.attempt_id)
        .fetch_one(&f.db.pool().await)
        .await
        .unwrap();
        assert_eq!(serde_json::from_value::<Projection>(attempt).unwrap(), p);
        assert_eq!(counts(&f).await, (4, 4));
    }
}

fn assert_unresolved(rows: &[Decision], expected: &[UnresolvedReason]) {
    assert_eq!(rows.len(), expected.len());
    for (row, expected) in rows.iter().zip(expected) {
        let Decision::Unresolved { reason } = row else {
            panic!("unresolved evidence");
        };
        assert_eq!(
            serde_json::to_value(reason).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }
}

#[tokio::test]
async fn cumulative_baseline_is_scoped_and_resets_and_changed_models_stay_unresolved() {
    let (f, s) = setup().await;
    let first = sample(&s, 1, 100);
    retain(&f, &s, &first, 0).await;
    let mut changed = sample(&s, 3, 200).body;
    if let ObservationKind::Usage { usage } = &mut changed.kind {
        usage.call.model = text("different-model");
    }
    let mut generation = sample(&s, 4, 300).body;
    if let ObservationKind::Usage { usage } = &mut generation.kind {
        usage.basis = CounterBasis::Cumulative {
            counter_id: text("codex-total:native-key"),
            counter_generation: 2,
        };
    }
    let mut other_counter = sample(&s, 5, 300).body;
    if let ObservationKind::Usage { usage } = &mut other_counter.kind {
        usage.basis = CounterBasis::Cumulative {
            counter_id: text("another-session"),
            counter_generation: 1,
        };
    }
    // While the first source is current: a reset, a changed model and other
    // counter keys stay unresolved, and a healthy follow-up replaces the
    // earlier contribution of the same verified counter.
    let current = packet(
        &f,
        vec![
            first,
            sample(&s, 2, 50),
            ObservationRecord::seal(Uuid::new_v4(), changed).unwrap(),
            ObservationRecord::seal(Uuid::new_v4(), generation).unwrap(),
            ObservationRecord::seal(Uuid::new_v4(), other_counter).unwrap(),
            sample(&s, 6, 200),
        ],
    );
    observations::ingest(&f.state, f.node.node_id, &current)
        .await
        .unwrap();
    let rows = decisions(&f).await;
    assert_eq!(rows.len(), 6);
    assert!(matches!(rows[0], Decision::Append { .. }));
    assert_unresolved(
        &rows[1..5],
        &[
            UnresolvedReason::CounterReset,
            UnresolvedReason::AttributionChanged,
            UnresolvedReason::MissingBaseline,
            UnresolvedReason::MissingBaseline,
        ],
    );
    let Decision::Append {
        fact,
        supersedes,
        previous_contribution,
    } = &rows[5]
    else {
        panic!("healthy same-source sample");
    };
    let Decision::Append { fact: head, .. } = &rows[0] else {
        unreachable!()
    };
    assert_eq!(supersedes.as_ref(), Some(&head.event));
    assert_eq!(previous_contribution.as_ref(), Some(&head.contribution));
    assert_eq!(fact.usage.call.model.as_str(), "gpt-5-codex");
    let p = projection(&f, &s).await;
    assert_eq!(p.known_subtotals, [200, 100, 0, 0, 0]);
    assert_eq!(p.canonical_calls, 1);
    assert_eq!(p.unresolved_events, 4);
    // A later generation supersedes the first source. Its own counter has no
    // verified baseline, and late usage from the revoked source is evidence only.
    let mut other_source = s.clone();
    other_source.source_id = Uuid::new_v4();
    other_source.generation = 2;
    observations::register_source(&f.state, &other_source)
        .await
        .unwrap();
    let superseded = packet(&f, vec![sample(&other_source, 7, 300), sample(&s, 8, 400)]);
    observations::ingest(&f.state, f.node.node_id, &superseded)
        .await
        .unwrap();
    let rows = decisions(&f).await;
    assert_unresolved(
        &rows[6..],
        &[
            UnresolvedReason::MissingBaseline,
            UnresolvedReason::AttributionChanged,
        ],
    );
    let p = projection(&f, &s).await;
    assert_eq!(p.known_subtotals, [200, 100, 0, 0, 0]);
    assert_eq!(p.canonical_calls, 1);
    assert_eq!(p.unresolved_events, 6);
    assert_eq!(counts(&f).await, (8, 8));
}

#[tokio::test]
async fn claude_per_call_accounting_needs_no_cumulative_baseline() {
    let (f, s) = setup().await;
    let mut calls = Vec::new();
    for sequence in 1..=2 {
        let mut body = event(&s, sequence, 10).body;
        if let ObservationKind::Usage { usage } = &mut body.kind {
            usage.call.model = text("claude-sonnet-4-5");
            usage.call.native_call_id = text(&format!("claude-call-{sequence}"));
        }
        calls.push(ObservationRecord::seal(Uuid::new_v4(), body).unwrap());
    }
    observations::ingest(&f.state, f.node.node_id, &packet(&f, calls))
        .await
        .unwrap();
    let p = projection(&f, &s).await;
    assert_eq!(p.known_subtotals, [20, 8, 0, 0, 0]);
    assert_eq!(p.canonical_calls, 2);
    for decision in decisions(&f).await {
        let Decision::Append { fact, .. } = decision else {
            panic!("per-call fact");
        };
        assert!(fact.baseline.is_none());
    }
}
