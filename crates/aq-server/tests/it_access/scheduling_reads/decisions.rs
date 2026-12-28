//! The poll decisions the scheduler records: one row per task and reason.
use aq_server::test_support::{TestDb, write_scheduling_decisions};
use uuid::Uuid;

const NOW: i64 = 1_800_000_000_000;

async fn rows(pool: &sqlx::PgPool, task: Uuid) -> Vec<(String, i64, i64, i64)> {
    sqlx::query_as(
        "SELECT reason,count,first_seen_at_ms,last_seen_at_ms
         FROM performance_scheduling_decisions WHERE task_id=$1 ORDER BY first_seen_at_ms,reason",
    )
    .bind(task)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_repeated_hold_keeps_one_row_with_a_count_and_a_changed_reason_adds_one() {
    let db = TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let task = Uuid::new_v4();
    let held = (Some(task), "zero_available_slots", None);
    // Polls in batches, as the flush writes them, and several in one batch.
    for poll in 0..95 {
        write_scheduling_decisions(&pool, &[held], NOW + poll)
            .await
            .unwrap();
    }
    write_scheduling_decisions(&pool, &[held; 5], NOW + 95)
        .await
        .unwrap();
    assert_eq!(
        rows(&pool, task).await,
        [("zero_available_slots".into(), 100, NOW, NOW + 95)]
    );
    write_scheduling_decisions(
        &pool,
        &[(Some(task), "composition_refused", None)],
        NOW + 200,
    )
    .await
    .unwrap();
    assert_eq!(
        rows(&pool, task).await,
        [
            ("zero_available_slots".into(), 100, NOW, NOW + 95),
            ("composition_refused".into(), 1, NOW + 200, NOW + 200),
        ]
    );
    // The per-minute counts still count every poll.
    let counted: i64 = sqlx::query_scalar(
        "SELECT sum(count)::bigint FROM performance_scheduling_minute WHERE reason='zero_available_slots'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counted, 100);
}

#[tokio::test]
async fn two_composition_refusals_record_two_causes() {
    let db = TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let task = Uuid::new_v4();
    let refused = |cause| (Some(task), "composition_refused", Some(cause));
    let route = refused("route_approval_missing");
    let binding = refused("node_not_eligible");
    write_scheduling_decisions(&pool, &[route, binding], NOW)
        .await
        .unwrap();
    write_scheduling_decisions(&pool, &[route], NOW + 1)
        .await
        .unwrap();
    let causes: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT reason,cause,count FROM performance_scheduling_decisions WHERE task_id=$1 ORDER BY cause",
    )
    .bind(task)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        causes,
        [
            ("composition_refused".into(), "node_not_eligible".into(), 1),
            (
                "composition_refused".into(),
                "route_approval_missing".into(),
                2
            ),
        ]
    );
}
