//! Retained observations whose source the server cannot admit when they
//! arrive: a source with no enrollment, and a released source whose final
//! drain is over. Ingest refuses both as unknown, as before, but keeps every
//! record in quarantine before its receipt acknowledges the sequence; an
//! operator recovery admits those whose source durable server evidence
//! authenticates. All on disposable fixture data.
use super::*;
use aq_observation_admission::{RefusalReason, RefusedSource};
use aq_server::observations::quarantine::{
    self, Class, Evidence, Predicted, Recoverability, Status as Seq, Unprovable,
};
use std::sync::atomic::Ordering;

fn usage(source: &OwnerSource, sequence: u64) -> ObservationRecord {
    let mut body = event(source, sequence, 10 * sequence).body;
    if let ObservationKind::Usage { usage } = &mut body.kind {
        usage.call.native_call_id = text(&format!("call-{sequence}"));
    }
    ObservationRecord::seal(Uuid::new_v4(), body).unwrap()
}

fn resealed(
    record: &ObservationRecord,
    change: impl FnOnce(&mut Observation),
) -> ObservationRecord {
    let mut body = record.body.clone();
    change(&mut body);
    ObservationRecord::seal(Uuid::new_v4(), body).unwrap()
}

async fn grace(f: &Fixture, ms: u64) {
    let pool = f.db.pool().await;
    let mut conn = pool.acquire().await.unwrap();
    let (mut limits, expected_revision) = aq_role_settings::observation_limits(&mut conn)
        .await
        .unwrap();
    limits.final_drain_grace_ms = ms;
    let mutation = aq_role_settings::Mutation {
        change: aq_role_settings::Change::ObservationLimits(limits),
        expected_revision,
        operation_id: Uuid::new_v4(),
    };
    aq_role_settings::apply(&pool, f.actor, &mutation, NOW as i64)
        .await
        .unwrap();
}

async fn scalar(f: &Fixture, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(&f.db.pool().await)
        .await
        .unwrap()
}

/// The node's cursor and its enrollments, refusals and quarantine.
async fn ledger_state(f: &Fixture) -> (i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT through_sequence FROM observation_nodes),(SELECT count(*) FROM observation_sources),\
         (SELECT count(*) FROM observation_source_refusals),(SELECT count(*) FROM observation_quarantine)",
    )
    .fetch_one(&f.db.pool().await)
    .await
    .unwrap()
}

async fn stored_sequences(f: &Fixture) -> Vec<i64> {
    sqlx::query_scalar("SELECT sequence FROM observation_events ORDER BY sequence")
        .fetch_all(&f.db.pool().await)
        .await
        .unwrap()
}

/// The node's three attempts, as the host audit found them: `ended` was
/// enrolled and its final drain is over, `unenrolled` ended without an
/// enrollment, and `live` is running.
struct Mixed {
    f: Fixture,
    ended: OwnerSource,
    unenrolled: OwnerSource,
    live: OwnerSource,
}

async fn mixed() -> Mixed {
    let (mut f, _) = seeded(Some(true)).await;
    accounting::install(&mut f, aq_selection::CredentialKind::ApiKey, vec![]);
    grace(&f, 1000).await;
    let derive = |f: &Fixture, attempt| {
        let state = f.state.clone();
        async move {
            observations::catalog::source_for_attempt(&state, attempt)
                .await
                .unwrap()
                .expect("the catalog covers the fixture's selection")
        }
    };
    let ended = derive(&f, f.profiled.offer.binding.attempt_id).await;
    observations::register_source(&f.state, &ended)
        .await
        .unwrap();
    observations::ingest(
        &f.state,
        f.node.node_id,
        &packet(&f, vec![usage(&ended, 1)]),
    )
    .await
    .unwrap();
    unenrolled_successor(&mut f, &ended).await;
    let unenrolled = derive(&f, f.profiled.offer.binding.attempt_id).await;
    unenrolled_successor(&mut f, &unenrolled).await;
    let live = derive(&f, f.profiled.offer.binding.attempt_id).await;
    // Both ended attempts: the enrolled one is released, its drain ends at NOW+1000.
    assert_eq!(observations::release_ended(&f.state).await.unwrap(), 1);
    f.time.store((NOW + 1001) as i64, Ordering::SeqCst);
    Mixed {
        f,
        ended,
        unenrolled,
        live,
    }
}

/// Sequences 2..=8: one admissible record, two of the expired drain, two of
/// the never-enrolled source, one under a source ID the catalog never
/// derived for its attempt, and one that claims the expired source with
/// another attempt's binding.
fn queued(m: &Mixed) -> Vec<ObservationRecord> {
    let rogue = resealed(&usage(&m.unenrolled, 7), |b| {
        b.provenance.source_id = Uuid::new_v4()
    });
    let borrowed = resealed(&usage(&m.unenrolled, 8), |b| {
        b.provenance.source_id = m.ended.source_id
    });
    vec![
        usage(&m.live, 2),
        usage(&m.ended, 3),
        usage(&m.ended, 4),
        usage(&m.unenrolled, 5),
        usage(&m.unenrolled, 6),
        rogue,
        borrowed,
    ]
}

fn outcomes(preflight: &quarantine::Preflight) -> Vec<(u64, Predicted)> {
    (preflight.entries.iter())
        .map(|e| (e.sequence, e.predicted.clone()))
        .collect()
}

fn held(class: Class, recovery: Recoverability) -> Predicted {
    Predicted::Quarantine { class, recovery }
}
const ENROLLED: Recoverability = Recoverability::Recoverable {
    evidence: Evidence::EnrolledAuthority,
};
const CATALOG: Recoverability = Recoverability::Recoverable {
    evidence: Evidence::CatalogDerivation,
};
fn unprovable(reason: Unprovable) -> Recoverability {
    Recoverability::Unprovable { reason }
}

#[tokio::test]
async fn preflight_predicts_a_mixed_batch_without_moving_the_cursor() {
    let m = mixed().await;
    let f = &m.f;
    let records = queued(&m);
    let untouched = ledger_state(f).await;
    assert_eq!(untouched, (1, 1, 0, 0));
    // The operator's preflight connects as the CLI does: no migration, and
    // read-only sessions.
    let mut reader = f.state.clone();
    reader.store = aq_server::store::Store::connect_read_only(f.db.options())
        .await
        .unwrap();
    // The live attempt's catalog source is not enrolled yet: the batch route
    // would enroll it first. The ended ones it cannot enroll.
    let first = quarantine::preflight(&reader, f.node.node_id, &records)
        .await
        .unwrap();
    assert_eq!(first.acknowledged_through, 1);
    assert_eq!(first.evaluated_at_ms, NOW as i64 + 1001);
    let expected = |live: Predicted| {
        vec![
            (2, live),
            (3, held(Class::ExpiredDrain, ENROLLED)),
            (4, held(Class::ExpiredDrain, ENROLLED)),
            (5, held(Class::MissingEnrollment, CATALOG)),
            (6, held(Class::MissingEnrollment, CATALOG)),
            (
                7,
                held(
                    Class::MissingEnrollment,
                    unprovable(Unprovable::SourceNotDerived),
                ),
            ),
            (
                8,
                held(Class::ExpiredDrain, unprovable(Unprovable::Binding)),
            ),
        ]
    };
    assert_eq!(outcomes(&first), expected(Predicted::AcceptAfterEnrollment));
    assert_eq!(ledger_state(f).await, untouched);
    observations::register_source(&f.state, &m.live)
        .await
        .unwrap();
    let second = quarantine::preflight(&f.state, f.node.node_id, &records)
        .await
        .unwrap();
    assert_eq!(outcomes(&second), expected(Predicted::Accept));
    assert_eq!(second.totals["quarantine"], 6);
    // Delivery does what the preflight predicted.
    let reply = observations::ingest(&f.state, f.node.node_id, &packet(f, records.clone()))
        .await
        .unwrap();
    assert_eq!(reply.receipt.through_sequence, Some(8));
    assert_eq!(stored_sequences(f).await, [1, 2]);
    let kept: Vec<(i64, String)> =
        sqlx::query_as("SELECT sequence,class FROM observation_quarantine ORDER BY sequence")
            .fetch_all(&f.db.pool().await)
            .await
            .unwrap();
    let predicted: Vec<(i64, String)> = (second.entries.iter())
        .filter_map(|e| match &e.predicted {
            Predicted::Quarantine { class, .. } => {
                Some((e.sequence as i64, class.as_str().to_owned()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(kept, predicted);
    // Records the node already had acknowledged, and a gap, are named as such.
    let again = quarantine::preflight(&reader, f.node.node_id, &records[..2])
        .await
        .unwrap();
    assert_eq!(
        outcomes(&again),
        [
            (
                2,
                Predicted::Acknowledged {
                    status: Seq::Accepted
                }
            ),
            (
                3,
                Predicted::Acknowledged {
                    status: Seq::Quarantined
                }
            ),
        ]
    );
    let gap = quarantine::preflight(&f.state, f.node.node_id, &[usage(&m.live, 10)])
        .await
        .unwrap();
    assert_eq!(outcomes(&gap), [(10, Predicted::SequenceGap)]);
    assert_eq!(counts(f).await, (8, 2));
}

#[tokio::test]
async fn no_record_is_lost_across_interruption_duplicates_and_ack_replay() {
    let m = mixed().await;
    let f = &m.f;
    observations::register_source(&f.state, &m.live)
        .await
        .unwrap();
    let pool = f.db.pool().await;
    let records = queued(&m);
    let upload = packet(f, records.clone());
    // The server fails before its receipt commits (an interrupted upload or
    // a crash): nothing is acknowledged and nothing is kept, so the worker
    // still owns every record.
    sqlx::raw_sql("CREATE FUNCTION quarantine_test_failure() RETURNS TRIGGER LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected receipt failure'; END $$; CREATE TRIGGER fail_receipt BEFORE INSERT ON observation_packets FOR EACH ROW EXECUTE FUNCTION quarantine_test_failure();").execute(&pool).await.unwrap();
    assert!(
        observations::ingest(&f.state, f.node.node_id, &upload)
            .await
            .is_err()
    );
    assert_eq!(counts(f).await, (1, 1));
    assert_eq!(
        scalar(f, "SELECT count(*) FROM observation_quarantine").await,
        0
    );
    sqlx::query("DROP TRIGGER fail_receipt ON observation_packets")
        .execute(&pool)
        .await
        .unwrap();
    // The retry commits: the receipt covers 2..=8, every unknown source is
    // listed as before, and the receipt's transaction kept each of their
    // records byte for byte.
    let reply = observations::ingest(&f.state, f.node.node_id, &upload)
        .await
        .unwrap();
    assert_eq!(reply.receipt.through_sequence, Some(8));
    let rogue = records[5].body.provenance.source_id;
    let mut expected = vec![
        RefusedSource {
            source_id: m.ended.source_id,
            generation: 1,
            reason: RefusalReason::UnknownSource,
        },
        RefusedSource {
            source_id: m.unenrolled.source_id,
            generation: 1,
            reason: RefusalReason::UnknownSource,
        },
        RefusedSource {
            source_id: rogue,
            generation: 1,
            reason: RefusalReason::UnknownSource,
        },
    ];
    expected.sort_by_key(|r| r.source_id);
    assert_eq!(reply.refused_sources, expected);
    assert_eq!(counts(f).await, (8, 2));
    let kept: Vec<(i64, Uuid, Value)> = sqlx::query_as(
        "SELECT sequence,message_id,record FROM observation_quarantine ORDER BY sequence",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let originals: Vec<(i64, Uuid, Value)> = (records[1..].iter())
        .map(|r| (r.body.sequence as i64, upload.body.message_id, json!(r)))
        .collect();
    assert_eq!(kept, originals);
    // The ACK was lost: the worker restarts and replays the exact packet. It
    // gets the same receipt; nothing is kept or charged twice.
    let bytes = scalar(f, "SELECT retained_bytes FROM observation_nodes").await;
    for _ in 0..2 {
        assert_eq!(
            observations::ingest(&f.state, f.node.node_id, &upload)
                .await
                .unwrap(),
            reply
        );
    }
    let (a, b) = tokio::join!(
        observations::ingest(&f.state, f.node.node_id, &upload),
        observations::ingest(&f.state, f.node.node_id, &upload)
    );
    assert_eq!((a.unwrap(), b.unwrap()), (reply.clone(), reply.clone()));
    assert_eq!(
        scalar(f, "SELECT count(*) FROM observation_quarantine").await,
        6
    );
    assert_eq!(
        scalar(f, "SELECT retained_bytes FROM observation_nodes").await,
        bytes
    );
    // A worker that lost its outbox state and re-sends the records under a
    // new message cannot re-acknowledge them either.
    assert!(matches!(
        observations::ingest(&f.state, f.node.node_id, &packet(f, records.clone())).await,
        Err(observations::Error::Conflict)
    ));
    assert_eq!(
        scalar(f, "SELECT count(*) FROM observation_quarantine").await,
        6
    );
    // Quarantined history is append-only.
    assert!(
        sqlx::query("DELETE FROM observation_quarantine")
            .execute(&pool)
            .await
            .is_err()
    );
    // Normal expiry still holds: the next record of the expired source is
    // refused and only kept, never admitted.
    let late = observations::ingest(
        &f.state,
        f.node.node_id,
        &packet(f, vec![usage(&m.ended, 9), usage(&m.live, 10)]),
    )
    .await
    .unwrap();
    assert_eq!(
        late.refused_sources,
        [RefusedSource {
            source_id: m.ended.source_id,
            generation: 1,
            reason: RefusalReason::UnknownSource,
        }]
    );
    assert_eq!(stored_sequences(f).await, [1, 2, 10]);
    assert_eq!(
        scalar(f, "SELECT count(*) FROM observation_quarantine").await,
        7
    );
}

#[tokio::test]
async fn recovery_admits_only_authenticated_facts_and_reconciles_every_sequence() {
    let m = mixed().await;
    let f = &m.f;
    observations::register_source(&f.state, &m.live)
        .await
        .unwrap();
    let pool = f.db.pool().await;
    let records = queued(&m);
    observations::ingest(&f.state, f.node.node_id, &packet(f, records.clone()))
        .await
        .unwrap();
    // A standing refusal is a refusal, not a quarantine: a fact under a
    // control parser refuses the live source for good.
    let control = resealed(&usage(&m.live, 9), |b| {
        b.provenance.parser = artifact(aq_observation_admission::CONTROL_PARSERS[0], b"x")
    });
    let refused = observations::ingest(&f.state, f.node.node_id, &packet(f, vec![control]))
        .await
        .unwrap();
    assert_eq!(
        refused.refused_sources[0].reason,
        RefusalReason::ControlShape
    );
    observations::ingest(
        &f.state,
        f.node.node_id,
        &packet(f, vec![usage(&m.live, 10)]),
    )
    .await
    .unwrap();
    assert_eq!(
        scalar(f, "SELECT count(*) FROM observation_quarantine").await,
        6
    );

    let report = quarantine::reconcile(&f.state, f.node.node_id, 1, 11)
        .await
        .unwrap();
    let statuses = |r: &quarantine::Reconciliation| {
        (r.entries.iter())
            .map(|e| (e.sequence, e.status, e.recovery))
            .collect::<Vec<_>>()
    };
    let before = vec![
        (1, Seq::Accepted, None),
        (2, Seq::Accepted, None),
        (3, Seq::Quarantined, Some(ENROLLED)),
        (4, Seq::Quarantined, Some(ENROLLED)),
        (5, Seq::Quarantined, Some(CATALOG)),
        (6, Seq::Quarantined, Some(CATALOG)),
        (
            7,
            Seq::Quarantined,
            Some(unprovable(Unprovable::SourceNotDerived)),
        ),
        (8, Seq::Quarantined, Some(unprovable(Unprovable::Binding))),
        (9, Seq::Refused, None),
        (10, Seq::Refused, None),
        (11, Seq::Unresolved, None),
    ];
    assert_eq!(statuses(&report), before);
    assert_eq!(report.acknowledged_through, 10);
    assert_eq!(
        report.entries[8].refused_sources[0].source_id,
        m.live.source_id
    );
    assert_eq!(
        report.entries[10].detail.as_deref(),
        Some("not_acknowledged")
    );
    assert_eq!(report.totals[&Seq::Quarantined], 6);
    // Reports are bounded.
    assert!(matches!(
        quarantine::reconcile(&f.state, f.node.node_id, 1, 1 + quarantine::MAX_RANGE).await,
        Err(observations::Error::Invalid)
    ));

    // A bounded first run: the oldest two, on the expired source's own enrollment.
    let first = Uuid::new_v4();
    let run = quarantine::recover(&f.state, f.node.node_id, first, 2)
        .await
        .unwrap();
    let recovered = |r: &quarantine::Recovery| {
        (r.recovered.iter())
            .map(|x| (x.sequence, x.evidence))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        recovered(&run),
        [
            (3, Evidence::EnrolledAuthority),
            (4, Evidence::EnrolledAuthority)
        ]
    );
    assert_eq!(run.remaining, 4);
    let run = quarantine::recover(&f.state, f.node.node_id, Uuid::new_v4(), 256)
        .await
        .unwrap();
    assert_eq!(
        recovered(&run),
        [
            (5, Evidence::CatalogDerivation),
            (6, Evidence::CatalogDerivation)
        ]
    );
    let left: Vec<(u64, Unprovable)> = run.held.iter().map(|h| (h.sequence, h.reason)).collect();
    assert_eq!(
        left,
        [(7, Unprovable::SourceNotDerived), (8, Unprovable::Binding)]
    );
    assert_eq!(run.remaining, 2);
    // Repeating admits nothing twice.
    let events = scalar(f, "SELECT event_count FROM observation_nodes").await;
    let again = quarantine::recover(&f.state, f.node.node_id, Uuid::new_v4(), 256)
        .await
        .unwrap();
    assert!(again.recovered.is_empty());
    assert_eq!(again.held.len(), 2);
    assert_eq!(
        scalar(f, "SELECT event_count FROM observation_nodes").await,
        events
    );
    // Recovered events are charged to their attempts' quota shares, as ingest
    // charges admitted ones (row retention subtracts them per attempt).
    assert_eq!(
        scalar(
            f,
            "SELECT COALESCE(sum(event_count),0)::bigint FROM observation_attempt_usage"
        )
        .await,
        events
    );
    // The recovered facts are in the ledger under their own attempts, with
    // the exact signed record; the unprovable ones are not, under any source.
    assert_eq!(stored_sequences(f).await, [1, 2, 3, 4, 5, 6]);
    let ledger: Vec<(i64, Uuid, Value)> = sqlx::query_as(
        "SELECT sequence,attempt_id,record FROM observation_events WHERE sequence BETWEEN 3 AND 6 ORDER BY sequence",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let originals: Vec<(i64, Uuid, Value)> = (records[1..5].iter())
        .map(|r| (r.body.sequence as i64, r.body.binding.attempt_id, json!(r)))
        .collect();
    assert_eq!(ledger, originals);
    assert_eq!(counts(f).await, (10, 6));
    for (source, calls) in [(&m.ended, 3), (&m.unenrolled, 2)] {
        let attempt = source.binding.attempt_id;
        let v: Value = sqlx::query_scalar(
            "SELECT projection FROM observation_attempt_projections WHERE attempt_id=$1",
        )
        .bind(attempt)
        .fetch_one(&pool)
        .await
        .unwrap();
        let projection: Projection = serde_json::from_value(v).unwrap();
        assert_eq!(projection.canonical_calls, calls, "{attempt}");
    }
    // Each admission is audited with its evidence; a catalog derivation
    // keeps the authority it derived.
    let audit: Vec<(i64, Uuid, String, Option<Value>)> = sqlx::query_as(
        "SELECT sequence,operation_id,evidence,authority FROM observation_quarantine_recoveries ORDER BY sequence",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(audit.len(), 4);
    assert_eq!(
        (audit[0].1, audit[0].2.as_str()),
        (first, "enrolled_authority")
    );
    assert!(audit[0].3.is_none());
    assert_eq!(audit[2].2, "catalog_derivation");
    assert_eq!(audit[2].3, Some(json!(m.unenrolled)));
    // The report now tells every sequence apart.
    let report = quarantine::reconcile(&f.state, f.node.node_id, 1, 11)
        .await
        .unwrap();
    let mut after = before;
    for entry in &mut after[2..6] {
        entry.1 = Seq::Recovered;
    }
    assert_eq!(statuses(&report), after);
    // The node's cursor never moved for any of it.
    assert_eq!(report.acknowledged_through, 10);
    assert!(matches!(
        quarantine::recover(&f.state, f.node.node_id, Uuid::new_v4(), 0).await,
        Err(observations::Error::Invalid)
    ));
}
