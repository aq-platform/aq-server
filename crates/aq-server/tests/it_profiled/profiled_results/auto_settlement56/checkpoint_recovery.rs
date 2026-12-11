use super::*;
use aq_server::{
    agent_access::questions::{self, DecisionRevision},
    execution::profiled::{Effects, Retention},
    profiled_execution::{expiry::check_checkpoint_recovery, replacement as scheduler},
};
use axum::http::StatusCode;

<<<<<<< HEAD
#[tokio::test]
async fn checkpoint_approval_survives_lost_notification_and_settles_once() {
    // Shared synthetic stopped-result fixture. No provider, browser, or
    // publication is involved. The retained commit is the unchanged base.
=======
/// State at the checkpoint boundary only: a stopped synthetic result whose
/// predecessor is releasable, one pending checkpoint question bound to the
/// exact report revision, and one Graph dependent. No provider, browser or
/// publication is involved. The retained commit is the unchanged base.
struct Boundary {
    env: AutoEnv,
    pool: sqlx::PgPool,
    report: Uuid,
    attempt: Uuid,
    task: Uuid,
    at: i64,
    revision: String,
    decision: Uuid,
    dependent: Uuid,
    candidate: scheduler::Replacement,
}

const OPTIONS: &str = r#"[
    {"option_id":"approve","label":"Approve","checkpoint_action":"approve"},
    {"option_id":"request_changes","label":"Request changes","checkpoint_action":"request_changes"}
]"#;

async fn boundary() -> Boundary {
>>>>>>> refs/remotes/central/main
    let env = Box::pin(auto_env_source(
        "not_required",
        StatusCode::OK,
        ReportSetup {
            changed: false,
            keep_checks: false,
            ..ReportSetup::default()
        },
    ))
    .await;
    let pool = env.f.db.pool().await;
    let report = env.report.report_id;
    let attempt = env.report.binding.attempt_id;
    let task = env.f.selection.lineage.task_id;
<<<<<<< HEAD
    let project = env.f.selection.lineage.project_id;
    let workspace = env.f.selection.lineage.workspace_id;
    let node = env.f.node.node_id;
=======
>>>>>>> refs/remotes/central/main
    let at = NOW as i64 + 1;
    env.f.time.store(at, Ordering::SeqCst);
    replacement::seed_native_offer_clock(&pool, attempt).await;

    // Seed the safe-release evidence at the checkpoint boundary. The normal
    // replacement owner would be able to release this finished predecessor.
    let mut tx = pool.begin().await.unwrap();
    let mut hot = aq_profiled_state::result_reads::lock_hot_state(&mut tx, attempt)
        .await
        .unwrap();
    hot.retention = Retention::Retained {
        receipt: artifact("synthetic-retention", b"checkpoint"),
    };
    hot.effects = Effects::Quiescent {
        receipt: artifact("synthetic-effects", b"quiescent"),
    };
    aq_profiled_state::result_reads::save_hot_state(&mut tx, attempt, &hot)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let assessment = scheduler::assess_task(&env.f.state, task, at as u64)
        .await
        .unwrap();
    let candidate = assessment
        .replacement()
<<<<<<< HEAD
        .unwrap_or_else(|| panic!("expected a releasable predecessor, got {assessment:?}"));
    assert_eq!(candidate.predecessor, attempt);
    assert!(candidate.needs_release);

    let decision = Uuid::new_v4();
=======
        .unwrap_or_else(|| panic!("expected a releasable predecessor, got {assessment:?}"))
        .clone();
    assert_eq!(candidate.predecessor, attempt);
    assert!(candidate.needs_release);

>>>>>>> refs/remotes/central/main
    let revision: String =
        sqlx::query_scalar("SELECT report_revision FROM result_revision_pins WHERE report_id=$1")
            .bind(report)
            .fetch_one(&pool)
            .await
            .unwrap();
<<<<<<< HEAD
    sqlx::query("INSERT INTO question_decisions
        (decision_id,attempt_id,operation_id,node_id,project_id,workspace_id,task_id,session,attempt_generation,
         question,question_digest,subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms,options)
        VALUES($1,$2,$3,$4,$5,$6,$7,$8,1,'Approve this checkpoint?','synthetic','1',1,'pending',$9,$10,$11,$12)")
        .bind(decision).bind(attempt).bind(Uuid::new_v4()).bind(node).bind(project).bind(workspace)
        .bind(task).bind(json!(env.report.binding.session)).bind(at + 60_000).bind(Uuid::new_v4()).bind(at)
        .bind(json!([
            {"option_id":"approve","label":"Approve","checkpoint_action":"approve"},
            {"option_id":"request_changes","label":"Request changes","checkpoint_action":"request_changes"}
        ]))
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO question_checkpoints VALUES($1,$2,$3,'explicit')")
        .bind(decision)
        .bind(report)
        .bind(&revision)
        .execute(&pool)
        .await
        .unwrap();
    let walkthrough = Uuid::new_v4();
    let ci = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO checkpoint_evidence_receipts
        (receipt_id,report_id,report_revision,commit_oid,kind,passed,recorded_at_ms,valid_until_ms)
        VALUES($1,$3,$4,$5,'walkthrough',true,$6,NULL),($2,$3,$4,$5,'ci',true,$6,$7)",
    )
    .bind(walkthrough)
    .bind(ci)
    .bind(report)
    .bind(&revision)
    .bind(&env.checkpoint)
    .bind(at)
    .bind(at + 60_000)
    .execute(&pool)
    .await
    .unwrap();

=======
>>>>>>> refs/remotes/central/main
    let dependent = Uuid::new_v4();
    let mut downstream = env.recovery.active.lock().unwrap().clone();
    downstream["id"] = json!(dependent);
    env.recovery.downstream.lock().unwrap().push(downstream);
<<<<<<< HEAD
    assert!(env.holds_task().await);
    assert!(!env.recovery.has_receipt.load(Ordering::SeqCst));

    let mut answer = pool.begin().await.unwrap();
    let (_, recorded) = questions::answer_choice_in(
        &env.f.state,
        &mut answer,
        env.f.actor,
        DecisionRevision::new(decision, 1),
        Uuid::new_v4(),
        "approve",
    )
    .await
    .unwrap();
    assert!(recorded.is_some());
    answer.commit().await.unwrap();
    drop(recorded); // Lose the process-local notification.

    let restarted = aq_server::AppState {
        store: env
            .f
            .state
            .store
            .clone()
            .with_pool_for_testing(env.f.db.pool().await),
        ..env.f.state.clone()
    };
    assert_eq!(
        scheduler::assess_task(&restarted, task, at as u64)
=======
    let mut b = Boundary {
        env,
        pool,
        report,
        attempt,
        task,
        at,
        revision,
        decision: Uuid::new_v4(),
        dependent,
        candidate,
    };
    b.decision = b.question().await;
    assert!(b.env.holds_task().await);
    assert!(!b.env.recovery.has_receipt.load(Ordering::SeqCst));
    b
}

impl Boundary {
    /// A pending checkpoint question bound to the exact report revision.
    async fn question(&self) -> Uuid {
        let e = &self.env;
        let decision = Uuid::new_v4();
        sqlx::query("INSERT INTO question_decisions
            (decision_id,attempt_id,operation_id,node_id,project_id,workspace_id,task_id,session,attempt_generation,
             question,question_digest,subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms,options)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,1,'Approve this checkpoint?','synthetic','1',1,'pending',$9,$10,$11,$12)")
            .bind(decision).bind(self.attempt).bind(Uuid::new_v4()).bind(e.f.node.node_id)
            .bind(e.f.selection.lineage.project_id).bind(e.f.selection.lineage.workspace_id)
            .bind(self.task).bind(json!(e.report.binding.session)).bind(self.at + 60_000)
            .bind(Uuid::new_v4()).bind(self.at)
            .bind(serde_json::from_str::<Value>(OPTIONS).unwrap())
            .execute(&self.pool).await.unwrap();
        sqlx::query("INSERT INTO question_checkpoints VALUES($1,$2,$3,'explicit')")
            .bind(decision)
            .bind(self.report)
            .bind(&self.revision)
            .execute(&self.pool)
            .await
            .unwrap();
        decision
    }

    /// Records the owner's choice through the real answer transaction, then
    /// drops its process-local notification and returns a restarted server
    /// state that shares only the database.
    async fn approve(&self) -> aq_server::AppState {
        let mut answer = self.pool.begin().await.unwrap();
        let (_, recorded) = questions::answer_choice_in(
            &self.env.f.state,
            &mut answer,
            self.env.f.actor,
            DecisionRevision::new(self.decision, 1),
            Uuid::new_v4(),
            "approve",
        )
        .await
        .unwrap();
        assert!(recorded.is_some());
        answer.commit().await.unwrap();
        drop(recorded); // Lose the process-local notification.
        self.restarted().await
    }

    async fn restarted(&self) -> aq_server::AppState {
        aq_server::AppState {
            store: self
                .env
                .f
                .state
                .store
                .clone()
                .with_pool_for_testing(self.env.f.db.pool().await),
            ..self.env.f.state.clone()
        }
    }

    /// A free-text answer to a question asked without options (as before
    /// format 229), recorded before format 265, with the pending evaluation
    /// row that migration 265 backfills for it. No answer wake was sent.
    async fn legacy_answer(&self, decision: Uuid, revision: i64, text: &str) {
        sqlx::query(
            "UPDATE question_decisions SET state='answered',decision_revision=$2,answer=$3,answered_by=$4,
             answer_operation_id=$5,receipt_digest=encode(sha256($5::text::bytea),'hex'),answered_at_ms=$6,
             delivery='{\"kind\":\"task_mail\"}',options=NULL WHERE decision_id=$1 AND state='pending'",
        )
        .bind(decision)
        .bind(revision)
        .bind(text)
        .bind(self.env.f.actor)
        .bind(Uuid::new_v4())
        .bind(self.at)
        .execute(&self.pool)
        .await
        .unwrap();
        // The exact backfill statement of migration 265, limited to this row.
        sqlx::query(
            "INSERT INTO checkpoint_evaluations(decision_id,answer_revision,task_id)
             SELECT decision_id,decision_revision,task_id FROM question_decisions
             JOIN question_checkpoints USING(decision_id) WHERE state='answered' AND decision_id=$1",
        )
        .bind(decision)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// A synthetic owner receipt bound to the report pin and a commit.
    async fn receipt(&self, kind: &str, commit: &str, recorded: i64, valid: Option<i64>) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO checkpoint_evidence_receipts
            (receipt_id,report_id,report_revision,commit_oid,kind,passed,recorded_at_ms,valid_until_ms)
            VALUES($1,$2,$3,$4,$5,true,$6,$7)",
        )
        .bind(id)
        .bind(self.report)
        .bind(&self.revision)
        .bind(commit)
        .bind(kind)
        .bind(recorded)
        .bind(valid)
        .execute(&self.pool)
        .await
        .unwrap();
        id
    }

    async fn evaluation(&self, decision: Uuid) -> String {
        sqlx::query_scalar("SELECT state FROM checkpoint_evaluations WHERE decision_id=$1")
            .bind(decision)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// Graph completions, dependent reads, settlement dispatches, attempts on
    /// the task or its dependent, releases and continuation requests.
    async fn effects(&self) -> (usize, usize, i64, i64, i64, i64) {
        let (dispatches, attempts, releases, continuations): (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT COALESCE(sum(dispatch_count),0) FROM profiled_auto_settlements WHERE report_id=$1),
                    (SELECT count(*) FROM execution_attempts WHERE task_id IN ($2,$3)),
                    (SELECT count(*) FROM profiled_replacement_releases WHERE task_id=$2),
                    (SELECT count(*) FROM checkpoint_continuation_requests WHERE predecessor=$4)",
        )
        .bind(self.report)
        .bind(self.task)
        .bind(self.dependent)
        .bind(self.attempt)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        (
            self.env.writes.load(Ordering::SeqCst),
            self.env.recovery.ready_reads.lock().unwrap().len(),
            dispatches,
            attempts,
            releases,
            continuations,
        )
    }

    async fn assert_settled_once(&self, walkthrough: Uuid, ci: Uuid) {
        assert_eq!(self.env.writes.load(Ordering::SeqCst), 1);
        assert_eq!(
            self.env.recovery.ready_reads.lock().unwrap().as_slice(),
            &[(self.dependent, true)]
        );
        assert!(!self.env.holds_task().await);
        let (disposition, dispatches, evidence): (String, i32, Value) = sqlx::query_as(
            "SELECT disposition,dispatch_count,evidence FROM profiled_auto_settlements WHERE report_id=$1",
        ).bind(self.report).fetch_one(&self.pool).await.unwrap();
        assert_eq!((disposition.as_str(), dispatches), ("confirmed", 1));
        assert_eq!(evidence["checkpoint"]["result"]["revision"], self.revision);
        assert_eq!(evidence["checkpoint"]["walkthrough_id"], json!(walkthrough));
        assert_eq!(evidence["checkpoint"]["ci_id"], json!(ci));
        assert_eq!(self.effects().await, (1, 1, 1, 1, 0, 0));
    }
}

#[tokio::test]
async fn checkpoint_approval_survives_lost_notification_and_settles_once() {
    let b = boundary().await;
    let walkthrough = b
        .receipt("walkthrough", &b.env.checkpoint, b.at, None)
        .await;
    let ci = b
        .receipt("ci", &b.env.checkpoint, b.at, Some(b.at + 60_000))
        .await;
    let restarted = b.approve().await;
    assert_eq!(
        scheduler::assess_task(&restarted, b.task, b.at as u64)
>>>>>>> refs/remotes/central/main
            .await
            .unwrap()
            .blocked(),
        Some("checkpoint_recovery_pending")
    );
    // A candidate selected before the answer loses to the new checkpoint
    // gate even when its internal release checks would otherwise pass.
    assert!(matches!(
<<<<<<< HEAD
        scheduler::release(&restarted, task, candidate).await,
=======
        scheduler::release(&restarted, b.task, &b.candidate).await,
>>>>>>> refs/remotes/central/main
        Err(aq_server::error::AppError::Conflict(reason)) if reason == "checkpoint_recovery_pending"
    ));
    check_checkpoint_recovery(&restarted).await.unwrap();
    check_checkpoint_recovery(&restarted).await.unwrap();

<<<<<<< HEAD
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        env.recovery.ready_reads.lock().unwrap().as_slice(),
        &[(dependent, true)]
    );
    assert!(!env.holds_task().await);
    let (disposition, dispatches, evidence): (String, i32, Value) = sqlx::query_as(
        "SELECT disposition,dispatch_count,evidence FROM profiled_auto_settlements WHERE report_id=$1",
    ).bind(report).fetch_one(&pool).await.unwrap();
    assert_eq!((disposition.as_str(), dispatches), ("confirmed", 1));
    assert_eq!(evidence["checkpoint"]["result"]["revision"], revision);
    assert_eq!(evidence["checkpoint"]["walkthrough_id"], json!(walkthrough));
    assert_eq!(evidence["checkpoint"]["ci_id"], json!(ci));
    let (evaluations, attempts, releases, continuations): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM checkpoint_evaluations WHERE decision_id=$1 AND state='settled'),
                (SELECT count(*) FROM execution_attempts WHERE task_id IN ($2,$3)),
                (SELECT count(*) FROM profiled_replacement_releases WHERE task_id=$2),
                (SELECT count(*) FROM checkpoint_continuation_requests WHERE predecessor=$4)",
    ).bind(decision).bind(task).bind(dependent).bind(attempt).fetch_one(&pool).await.unwrap();
    assert_eq!(
        (evaluations, attempts, releases, continuations),
        (1, 1, 0, 0)
    );
=======
    b.assert_settled_once(walkthrough, ci).await;
    assert_eq!(b.evaluation(b.decision).await, "settled");

    // Further sweeps after another restart find nothing left to do.
    let again = b.restarted().await;
    for _ in 0..3 {
        check_checkpoint_recovery(&again).await.unwrap();
    }
    b.assert_settled_once(walkthrough, ci).await;
    assert_eq!(b.evaluation(b.decision).await, "settled");
}

/// CP5/CP6-like: an already settled checkpoint, plus a legacy answer on the
/// same report that migration 265 backfilled as pending after settlement.
/// Neither the settled evaluation nor the backfilled one takes any action.
#[tokio::test]
async fn settled_checkpoint_and_backfilled_legacy_answer_take_no_action() {
    let b = boundary().await;
    let walkthrough = b
        .receipt("walkthrough", &b.env.checkpoint, b.at, None)
        .await;
    let ci = b
        .receipt("ci", &b.env.checkpoint, b.at, Some(b.at + 60_000))
        .await;
    let restarted = b.approve().await;
    check_checkpoint_recovery(&restarted).await.unwrap();
    b.assert_settled_once(walkthrough, ci).await;

    let legacy = b.question().await;
    b.legacy_answer(legacy, 2, "approved").await;
    assert_eq!(b.evaluation(legacy).await, "pending");
    let restarted = b.restarted().await;
    for _ in 0..3 {
        check_checkpoint_recovery(&restarted).await.unwrap();
    }
    b.assert_settled_once(walkthrough, ci).await;
    assert_eq!(b.evaluation(b.decision).await, "settled");
    // No claim holds the settled task and no release exists, so the
    // evaluator has nothing to act on. It routes no review either, which
    // would have moved the row to 'review' or 'delivered'.
    assert_eq!(b.evaluation(legacy).await, "pending");
}

/// A legacy free-text approval (no option, no answer wake) whose recovery
/// evidence has expired waits; a fresh receipt on another commit still waits;
/// only a fresh receipt for the reviewed commit settles, and exactly once.
#[tokio::test]
async fn legacy_approval_waits_for_matching_unexpired_evidence() {
    let b = boundary().await;
    let walkthrough = b
        .receipt("walkthrough", &b.env.checkpoint, b.at - 10_000, None)
        .await;
    b.receipt("ci", &b.env.checkpoint, b.at - 10_000, Some(b.at - 1))
        .await;
    b.legacy_answer(b.decision, 2, "Approved.").await;
    let restarted = b.restarted().await;
    let waiting = (0, 0, 0, 1, 0, 0);

    // Expired CI: the sweep waits and leaves the replacement gate closed.
    for _ in 0..2 {
        check_checkpoint_recovery(&restarted).await.unwrap();
    }
    assert_eq!(b.effects().await, waiting);
    assert_eq!(b.evaluation(b.decision).await, "pending");
    assert!(b.env.holds_task().await);
    assert_eq!(
        scheduler::assess_task(&restarted, b.task, b.at as u64)
            .await
            .unwrap()
            .blocked(),
        Some("checkpoint_recovery_pending")
    );

    // A fresh, passing receipt for a different commit does not match.
    let other: String = b
        .env
        .checkpoint
        .chars()
        .map(|c| if c == '0' { '1' } else { '0' })
        .collect();
    b.receipt("ci", &other, b.at - 5, Some(b.at + 60_000)).await;
    check_checkpoint_recovery(&restarted).await.unwrap();
    assert_eq!(b.effects().await, waiting);
    assert_eq!(b.evaluation(b.decision).await, "pending");

    // A receipt recorded after the clock is not yet evidence.
    let late = b.at + 5;
    b.receipt("ci", &b.env.checkpoint, late, Some(late + 60_000))
        .await;
    check_checkpoint_recovery(&restarted).await.unwrap();
    assert_eq!(b.effects().await, waiting);

    // Once the fake clock passes it, the matching receipt settles once.
    b.env.f.time.store(late + 1, Ordering::SeqCst);
    let ci: Uuid = sqlx::query_scalar(
        "SELECT receipt_id FROM checkpoint_evidence_receipts WHERE kind='ci' AND recorded_at_ms=$1",
    )
    .bind(late)
    .fetch_one(&b.pool)
    .await
    .unwrap();
    let restarted = b.restarted().await;
    for _ in 0..3 {
        check_checkpoint_recovery(&restarted).await.unwrap();
    }
    b.assert_settled_once(walkthrough, ci).await;
    assert_eq!(b.evaluation(b.decision).await, "settled");
>>>>>>> refs/remotes/central/main
}
