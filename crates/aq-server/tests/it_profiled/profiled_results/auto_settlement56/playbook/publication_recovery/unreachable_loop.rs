//! Task 0890c907-cb15-4970-91bc-20261210e734 (aq-dashboard task 5a1c7e20): a
//! publication refused before dispatch as `unreachable`, then a supervisor's
//! `result.publication.redispatch` queued with no publication operation. AQ
//! released the attempt and started another without any action, delivery held
//! each new result as `actorless_lineage`, and the queued request stayed queued
//! with a null operation for good. Now the undecided result keeps its claim
//! with a typed wait, and the queued request either dispatches or is shown
//! refused with a typed reason.
use super::*;
use aq_delivery::git_grant::{self, PUBLICATION_REDISPATCH_PENDING, PUBLICATION_UNREACHABLE};
use aq_delivery::result_guard::ACTORLESS_LINEAGE;

impl Case {
    /// A later delivery run's `branch.publish` refused before dispatch as
    /// `unreachable`, completed `after_ms` after the database clock's now.
    async fn refused_unreachable(&self, after_ms: i64) -> Uuid {
        let mut request = self.request();
        request["answer_note"] = json!("publication_not_dispatched");
        let op = self
            .original_with(request, json!({"reason":"unreachable"}))
            .await;
        sqlx::query("UPDATE playbook_host_operations SET created_at_ms=(extract(epoch FROM clock_timestamp())*1000)::bigint+$2,completed_at_ms=(extract(epoch FROM clock_timestamp())*1000)::bigint+$2 WHERE operation_id=$1")
            .bind(op)
            .bind(after_ms)
            .execute(&self.pool)
            .await
            .unwrap();
        op
    }
    /// What keeps the task's claiming attempt from being released and replaced.
    async fn gate(&self) -> Option<&'static str> {
        let mut db = self.pool.acquire().await.unwrap();
        git_grant::held_gate(&mut db, self.id.task_id)
            .await
            .unwrap()
    }
    /// The `result.publication.show` row of one redispatch request.
    async fn shown(&self, operation: Uuid) -> Value {
        let page = publication::inspect(&self.pool, &self.id, None)
            .await
            .unwrap();
        page["redispatches"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["operation_id"] == json!(operation))
            .cloned()
            .unwrap()
    }
}

#[tokio::test]
async fn an_unreachable_publication_keeps_the_claim_with_a_typed_wait_and_is_not_held_actorless() {
    let c = Box::pin(Case::new()).await;
    assert_eq!(c.gate().await, None, "no publication yet");
    c.refused_unreachable(0).await;
    assert_eq!(c.gate().await, Some(PUBLICATION_UNREACHABLE));
    // The scheduler, stall ladder and closure release all assess through the gate.
    let assessed =
        aq_server::profiled_execution::replacement::assess_task(&c.env.f.state, c.id.task_id, NOW)
            .await
            .unwrap();
    assert!(
        !matches!(
            assessed,
            aq_server::profiled_execution::replacement::Assessment::Replace(_)
        ),
        "{assessed:?}"
    );
    // The wait is an owner-overridable hold, not a silent release.
    assert_eq!(
        aq_machine_control::holds::budget_code(PUBLICATION_UNREACHABLE),
        Some(PUBLICATION_UNREACHABLE)
    );
    assert!(!aq_machine_control::holds::is_hold(PUBLICATION_UNREACHABLE));
    // The result of the attempt itself is not held as actorless_lineage.
    let mut db = c.pool.acquire().await.unwrap();
    let held = aq_delivery::result_guard::hold_if_protected(
        &mut db,
        (c.id.task_id, c.id.attempt_id, c.id.report_id),
        None,
        NOW as i64,
    )
    .await
    .unwrap();
    assert_ne!(held, Some(ACTORLESS_LINEAGE));
    drop(db);
    assert_ne!(
        c.decision().await,
        Some(("held".into(), Some(ACTORLESS_LINEAGE.into())))
    );
    assert!(c.env.holds_task().await, "AQ did not release the attempt");
    // An owner retry records an override for the attempt, which lifts the wait.
    sqlx::query("INSERT INTO task_limit_overrides(operation_id,task_id,attempt_id,hold_code,reason,actor,recorded_at_ms) VALUES($1,$2,$3,$4,'owner retry','owner@localhost',1)")
        .bind(Uuid::new_v4())
        .bind(c.id.task_id)
        .bind(c.id.attempt_id)
        .bind(PUBLICATION_UNREACHABLE)
        .execute(&c.pool)
        .await
        .unwrap();
    assert_eq!(c.gate().await, None);
}

#[tokio::test]
async fn a_queued_redispatch_refused_again_or_released_settles_refused_with_a_typed_reason() {
    let c = Box::pin(Case::new()).await;
    c.refused_unreachable(-1_000).await;
    let operation = Uuid::new_v4();
    let receipt = publication::authorize_redispatch(&c.pool, &c.id, operation, c.env.f.actor)
        .await
        .unwrap();
    assert_eq!(receipt["state"], "queued");
    assert!(receipt["publication_operation_id"].is_null(), "{receipt}");
    // While the request waits for its announcement, AQ keeps the claim.
    assert_eq!(c.gate().await, Some(PUBLICATION_REDISPATCH_PENDING));
    assert_eq!(c.shown(operation).await["state"], "queued");

    // The publication the request queued is refused before dispatch again.
    let refused = c.refused_unreachable(60_000).await;
    let row = c.shown(operation).await;
    assert_eq!(row["state"], "refused", "{row}");
    assert_eq!(row["refusal_reason"], "refused_before_dispatch", "{row}");
    assert_eq!(
        row["refusal_detail"]["operation_id"],
        json!(refused),
        "{row}"
    );
    assert_eq!(row["refusal_detail"]["reason"], "unreachable", "{row}");
    assert!(row["publication_operation_id"].is_null(), "{row}");
    // The attempt still keeps its claim, now with the unreachable wait.
    assert_eq!(c.gate().await, Some(PUBLICATION_UNREACHABLE));
    assert!(c.env.holds_task().await);

    // A request whose attempt no longer holds the task can never be carried.
    // The release guard requires an owner-verified release record, so the
    // fixture bypasses it as the other released-attempt fixtures do.
    let mut tx = c.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(c.id.attempt_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let row = c.shown(operation).await;
    assert_eq!(row["state"], "refused", "{row}");
    assert_eq!(row["refusal_reason"], "attempt_released", "{row}");
}

#[tokio::test]
async fn a_queued_redispatch_dispatches_a_publication_operation_and_lifts_the_wait() {
    let c = Box::pin(Case::new()).await;
    c.refused_unreachable(-1_000).await;
    let operation = Uuid::new_v4();
    let receipt = publication::authorize_redispatch(&c.pool, &c.id, operation, c.env.f.actor)
        .await
        .unwrap();
    assert_eq!(receipt["state"], "queued");
    assert_eq!(c.gate().await, Some(PUBLICATION_REDISPATCH_PENDING));

    c.journal.push_allowed.store(true, Ordering::SeqCst);
    let (step, first) = c.duplicate_with_id().await;
    assert_eq!(step.outcome, "published");
    // The host records the completion of the operation that carried the request.
    sqlx::query("UPDATE playbook_host_operations SET status='published',output=$2,created_at_ms=(extract(epoch FROM clock_timestamp())*1000)::bigint+60000,completed_at_ms=(extract(epoch FROM clock_timestamp())*1000)::bigint+60000 WHERE operation_id=$1")
        .bind(first)
        .bind(&step.output)
        .execute(&c.pool)
        .await
        .unwrap();
    let row = c.shown(operation).await;
    assert_eq!(row["state"], "dispatched", "{row}");
    assert_eq!(row["publication_operation_id"], json!(first), "{row}");
    assert!(row.get("refusal_reason").is_none(), "{row}");
    assert_eq!(
        c.gate().await,
        None,
        "nothing is queued or refused any more"
    );
    assert_ne!(
        c.decision().await,
        Some(("held".into(), Some(ACTORLESS_LINEAGE.into())))
    );
}
