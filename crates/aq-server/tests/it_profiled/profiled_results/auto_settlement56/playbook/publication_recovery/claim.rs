//! Task 0890c907-cb15-4970-91bc-20261210e734 (aq-dashboard task 5a1c7e20). A
//! result's publication was refused before dispatch (`publication_not_dispatched`,
//! reason `unreachable`), which is also how delivery answers the publication of
//! a result it holds as `actorless_lineage`. A supervisor's
//! `result.publication.redispatch` lifted the hold and queued a first
//! publication with no operation. Only an announcement of a result whose attempt
//! holds the task carries that request. With no decision left, the scheduler
//! released the stopped attempt and started another without any owner or
//! supervisor action, so the request stayed queued with a null operation for
//! good, the new attempt's result was held `actorless_lineage` again, and the
//! next redispatch repeated it.
//!
//! Now the attempt keeps its claim with a typed wait while the request is
//! queued, or while its result's latest publication was refused as
//! `unreachable`. The request either dispatches (a publication operation is
//! named) or is listed refused with a typed reason.
use super::*;
use aq_delivery::git_grant::{self, PUBLICATION_REDISPATCH_PENDING, PUBLICATION_UNREACHABLE};
use aq_delivery::result_guard::ACTORLESS_LINEAGE;
use aq_server::profiled_execution::{
    expiry::ReworkSweep,
    replacement::{self, Assessment},
};

impl Case {
    /// A successful result whose source was pushed, as the held-result sweep
    /// reconciles it (the owner retry fixture).
    async fn pushed() -> Self {
        use aq_admission::transport::ProcessOutcome;
        let env = Box::pin(super::super::owner_retry::held_retry_env(
            ProcessOutcome::Success,
        ))
        .await;
        Self::of(env).await
    }
    /// What the scheduler decides for the task now.
    async fn assess(&self) -> Assessment {
        replacement::assess_task(&self.env.f.state, self.id.task_id, NOW + 1)
            .await
            .unwrap()
    }
    /// What keeps the claiming attempt from being released and replaced.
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
        let rows = page["redispatches"].as_array().unwrap();
        let row = rows
            .iter()
            .find(|row| row["operation_id"] == json!(operation));
        row.cloned().unwrap()
    }
    /// How many attempts the task has had.
    async fn attempts(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(self.id.task_id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    /// A `branch.publish` of the result refused before dispatch as `reason`,
    /// created `after_ms` after the database clock (`None`: just before the
    /// fixture's `NOW`, before any request or later publication).
    async fn refused_before_dispatch(&self, reason: &str, after_ms: Option<i64>) -> Uuid {
        let mut request = self.request();
        request["answer_note"] = json!("publication_not_dispatched");
        let op = self
            .original_with(request, json!({ "reason": reason }))
            .await;
        let at = "CASE WHEN $2::bigint IS NULL THEN $3::bigint-1 ELSE (extract(epoch FROM clock_timestamp())*1000)::bigint+$2 END";
        sqlx::query(&format!("UPDATE playbook_host_operations SET created_at_ms={at},completed_at_ms={at} WHERE operation_id=$1"))
            .bind(op)
            .bind(after_ms)
            .bind(NOW as i64)
            .execute(&self.pool)
            .await
            .unwrap();
        op
    }
    /// Delivery held the result as `actorless_lineage` once its effects were
    /// reconciled (here by the held-result sweep under a policy hold): its
    /// source is retained and its effects are quiescent, so nothing but a
    /// delivery gate keeps a replacement from being admitted.
    async fn held_actorless_and_reconciled(&self) {
        super::super::super::replacement::seed_native_offer_clock(&self.pool, self.id.attempt_id)
            .await;
        sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','policy',$3)")
            .bind(self.id.report_id)
            .bind(self.id.task_id)
            .bind(NOW as i64)
            .execute(&self.pool)
            .await
            .unwrap();
        ReworkSweep::default()
            .tick(&self.env.f.state)
            .await
            .unwrap();
        sqlx::query("UPDATE delivery_decisions SET reason=$2 WHERE result_id=$1")
            .bind(self.id.report_id)
            .bind(ACTORLESS_LINEAGE)
            .execute(&self.pool)
            .await
            .unwrap();
        let facts: (String, String) = sqlx::query_as("SELECT state#>>'{retention,kind}',state#>>'{effects,kind}' FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(self.id.attempt_id)
            .fetch_one(&self.pool)
            .await
            .unwrap();
        assert_eq!(facts, ("retained".into(), "quiescent".into()));
        assert_eq!(
            self.assess().await,
            Assessment::Blocked("delivery_policy_held")
        );
    }
    /// The supervisor's `result.publication.redispatch`: it lifts the hold and
    /// queues the first publication.
    async fn redispatch_first(&self) -> Uuid {
        let operation = Uuid::new_v4();
        let receipt =
            publication::authorize_redispatch(&self.pool, &self.id, operation, self.env.f.actor)
                .await
                .unwrap();
        assert_eq!(receipt["state"], "queued");
        assert!(receipt["publication_operation_id"].is_null(), "{receipt}");
        operation
    }
    /// The result's attempt released its claim (a later owner action).
    async fn release(&self) {
        let mut tx = self.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
            .bind(self.id.attempt_id)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    /// The owner retried the attempt: an override recorded for it.
    async fn owner_override(&self, code: &str) {
        let o = aq_machine_control::holds::Override {
            operation_id: Uuid::new_v4(),
            attempt_id: self.id.attempt_id,
            hold_code: code.into(),
            reason: "The publication target is reachable again".into(),
            actor: "owner@localhost".into(),
            recorded_at_ms: NOW as i64 + 1,
            spent_microunits: None,
        };
        let mut conn = self.pool.acquire().await.unwrap();
        aq_machine_control::holds::record_override(
            &mut conn,
            self.id.task_id,
            &o,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    }
}

/// The aq-dashboard sequence up to the stuck request: held `actorless_lineage`
/// after an `unreachable` refusal, reconciled, then a supervisor redispatch.
/// The claim stays until the next announcement carries the request, and that
/// publication names its operation.
#[tokio::test]
async fn a_queued_redispatch_keeps_the_claim_until_its_publication_dispatches() {
    let c = Box::pin(Case::pushed()).await;
    c.refused_before_dispatch("unreachable", None).await;
    c.held_actorless_and_reconciled().await;
    let operation = c.redispatch_first().await;
    assert_eq!(c.decision().await, None, "the redispatch lifted the hold");
    // Before, nothing kept the claim: the scheduler replaced the attempt here.
    assert_eq!(c.gate().await, Some(PUBLICATION_REDISPATCH_PENDING));
    assert_eq!(
        c.assess().await,
        Assessment::Blocked(PUBLICATION_REDISPATCH_PENDING)
    );
    assert!(c.env.holds_task().await);
    assert_eq!(c.attempts().await, 1, "no generation started");
    assert_eq!(c.shown(operation).await["state"], "queued");

    // The next announcement carries it: the exact result is pushed once.
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    let (step, first) = c.duplicate_with_id().await;
    retainable(&step);
    assert_eq!(step.outcome, "published");
    assert_eq!(c.pushes(), [(first, None, Some(c.id.head.clone()))]);
    let row = c.shown(operation).await;
    assert_eq!(row["state"], "dispatched");
    assert_eq!(row["publication_operation_id"], json!(first));
    assert_eq!(
        c.gate().await,
        None,
        "the claim waits on its publication no longer"
    );
    // The result was never held again; its attempt is the task's only one.
    let mut db = c.pool.acquire().await.unwrap();
    let held = aq_delivery::result_guard::hold_if_protected(
        &mut db,
        (c.id.task_id, c.id.attempt_id, c.id.report_id),
        None,
        NOW as i64,
    )
    .await
    .unwrap();
    assert_eq!(held, None);
    assert_eq!(c.attempts().await, 1);
}

/// A queued request that no announcement can carry any more is listed refused
/// with a typed reason and what refused it, never queued with no operation.
#[tokio::test]
async fn a_queued_redispatch_that_cannot_be_carried_is_refused_with_a_typed_reason() {
    let c = Box::pin(Case::new()).await;
    let operation = c.redispatch_first().await;
    assert_eq!(c.shown(operation).await["state"], "queued");
    assert_eq!(c.gate().await, Some(PUBLICATION_REDISPATCH_PENDING));

    // Delivery decided the result since: a held result is not announced.
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','policy',$3)")
        .bind(c.id.report_id)
        .bind(c.id.task_id)
        .bind(NOW as i64)
        .execute(&c.pool)
        .await
        .unwrap();
    let row = c.shown(operation).await;
    assert_eq!(row["state"], "refused", "{row}");
    assert_eq!(row["refusal_reason"], "delivery_decision");
    assert_eq!(row["refusal_detail"]["reason"], "policy");
    assert!(row["publication_operation_id"].is_null());
    sqlx::query("DELETE FROM delivery_decisions WHERE result_id=$1")
        .bind(c.id.report_id)
        .execute(&c.pool)
        .await
        .unwrap();
    assert_eq!(c.shown(operation).await["state"], "queued");

    // The publication that carried it was refused before dispatch again.
    let refused = c.refused_before_dispatch("unreachable", Some(1_000)).await;
    let row = c.shown(operation).await;
    assert_eq!(row["state"], "refused", "{row}");
    assert_eq!(row["refusal_reason"], "refused_before_dispatch");
    assert_eq!(row["refusal_detail"]["operation_id"], json!(refused));
    assert_eq!(row["refusal_detail"]["reason"], "unreachable");
    // Its attempt keeps the claim, now waiting on the unreachable publication.
    assert_eq!(c.gate().await, Some(PUBLICATION_UNREACHABLE));
    assert!(c.env.holds_task().await);

    // A later publication still running carries the request again.
    let running = c.original_with(c.request(), Value::Null).await;
    sqlx::query("UPDATE playbook_host_operations SET status='running',output=NULL,completed_at_ms=NULL,created_at_ms=(extract(epoch FROM clock_timestamp())*1000)::bigint+2000 WHERE operation_id=$1")
        .bind(running)
        .execute(&c.pool)
        .await
        .unwrap();
    assert_eq!(c.shown(operation).await["state"], "queued");
    sqlx::query("UPDATE playbook_host_operations SET status='refused',output='{\"reason\":\"no_branch\"}'::jsonb,completed_at_ms=created_at_ms,request=request||'{\"answer_note\":\"publication_not_dispatched\"}'::jsonb WHERE operation_id=$1")
        .bind(running)
        .execute(&c.pool)
        .await
        .unwrap();
    let row = c.shown(operation).await;
    assert_eq!(row["refusal_reason"], "refused_before_dispatch");
    assert_eq!(row["refusal_detail"]["reason"], "no_branch");

    // An owner released the attempt: the result is no longer announced.
    let c = Box::pin(Case::new()).await;
    let operation = c.redispatch_first().await;
    c.release().await;
    let row = c.shown(operation).await;
    assert_eq!(row["state"], "refused", "{row}");
    assert_eq!(row["refusal_reason"], "attempt_released");
    assert!(row["publication_operation_id"].is_null());
}

/// The publication of the redispatched result is refused before dispatch as
/// `unreachable` again. The attempt keeps its claim with a typed, owner
/// overridable wait instead of being released and replaced, and its result is
/// not held `actorless_lineage`. An owner retry ends the wait.
#[tokio::test]
async fn an_unreachable_publication_keeps_the_claim_with_a_typed_wait_and_is_not_held_actorless() {
    let c = Box::pin(Case::pushed()).await;
    assert_eq!(c.gate().await, None, "no publication yet");
    c.refused_before_dispatch("unreachable", None).await;
    assert_eq!(c.gate().await, Some(PUBLICATION_UNREACHABLE));
    c.held_actorless_and_reconciled().await;
    let operation = c.redispatch_first().await;
    let refused = c.refused_before_dispatch("unreachable", Some(1_000)).await;
    let row = c.shown(operation).await;
    assert_eq!(row["state"], "refused");
    assert_eq!(row["refusal_detail"]["operation_id"], json!(refused));

    // Before, the attempt was replaced here and the replacement held actorless.
    assert_eq!(
        c.assess().await,
        Assessment::Blocked(PUBLICATION_UNREACHABLE)
    );
    assert!(c.env.holds_task().await);
    assert_eq!(c.attempts().await, 1, "no generation started");
    assert_eq!(c.decision().await, None, "not held actorless_lineage again");
    let mut db = c.pool.acquire().await.unwrap();
    let held = aq_delivery::result_guard::hold_if_protected(
        &mut db,
        (c.id.task_id, c.id.attempt_id, c.id.report_id),
        None,
        NOW as i64,
    )
    .await
    .unwrap();
    assert_eq!(held, None);
    drop(db);
    // The wait is typed and actionable: an owner retry overrides it.
    use aq_machine_control::holds;
    assert_eq!(
        holds::budget_code(PUBLICATION_UNREACHABLE),
        Some(PUBLICATION_UNREACHABLE)
    );
    assert!(!holds::is_hold(PUBLICATION_UNREACHABLE));
    assert!(holds::phrase(PUBLICATION_UNREACHABLE).contains("unreachable"));
    c.owner_override(PUBLICATION_UNREACHABLE).await;
    assert_eq!(c.gate().await, None);
    let Assessment::Replace(r) = c.assess().await else {
        panic!("an owner override replaces the attempt");
    };
    assert_eq!((r.predecessor, r.needs_release), (c.id.attempt_id, true));
}
