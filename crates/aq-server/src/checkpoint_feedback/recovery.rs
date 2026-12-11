//! Re-evaluate committed checkpoint answers from owner records. The cursor is
//! disposable. Only the action owners can complete a task or admit a worker.
use crate::{
    AppState,
    agent_access::{questions, supervisor_conversation},
    error::{AppError, db},
    profiled_execution::{replacement, results, settlement},
};
use aq_wait_engine::question::{
    CheckpointAction, CommentIntent, DecisionRevision, ResultLink, comment_intent,
    recovery::{
        self as evaluator, Action, Binding, Claim, Decision, Released, Review, Verdict, Wait,
    },
};
use sqlx::{PgConnection, Postgres, Row, Transaction};
use uuid::Uuid;

pub(crate) const FORMAT: u32 = 265;
pub(crate) const BLOCKED: &str = "checkpoint_recovery_pending";

pub(super) async fn available(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    let format: String =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_one(conn)
            .await?;
    Ok(format.parse().is_ok_and(|v: u32| v >= FORMAT))
}

pub(crate) async fn blocks_replacement(
    conn: &mut PgConnection,
    task: Uuid,
) -> Result<bool, AppError> {
    if !available(conn).await.map_err(db)? {
        return Ok(false);
    }
    // An older holder's answer cannot block a newer attempt. The producer
    // still requires the normal safe-release and budget facts for admission.
    sqlx::query_scalar(
        "SELECT COALESCE((
            SELECT e.state IN ('pending','review','dependents')
            FROM checkpoint_evaluations e JOIN question_decisions d USING(decision_id)
            WHERE e.task_id=$1 AND d.attempt_id=(
                SELECT a.attempt_id FROM execution_attempts a WHERE a.task_id=$1
                ORDER BY a.holds_task DESC,
                  COALESCE((a.state#>>'{offer,binding,assignment_generation}')::bigint,
                           (a.state#>>'{offer,attempt,generation}')::bigint) DESC NULLS LAST,
                  a.attempt_id DESC LIMIT 1)
            ORDER BY d.created_at_ms DESC,d.decision_id DESC LIMIT 1),false)",
    )
    .bind(task)
    .fetch_one(conn)
    .await
    .map_err(db)
}

/// A checkpoint answer that asks for work can reach a continuation, while
/// the reviewed revision still requires checkpoint approval to settle.
pub(crate) async fn blocks_settlement(
    conn: &mut PgConnection,
    report: Uuid,
) -> Result<bool, AppError> {
    if !available(conn).await.map_err(db)? {
        return Ok(false);
    }
    sqlx::query_scalar("SELECT EXISTS(SELECT FROM question_checkpoints WHERE report_id=$1)")
        .bind(report)
        .fetch_one(conn)
        .await
        .map_err(db)
}

/// A parked wait can already have an outcome when its checkpoint is
/// answered. That outcome cannot start a worker before checkpoint evaluation.
pub(crate) async fn blocks_wait_resume(
    conn: &mut PgConnection,
    wait: Uuid,
) -> Result<bool, sqlx::Error> {
    if !available(conn).await? {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM checkpoint_evaluations e JOIN question_decisions d USING(decision_id)
         WHERE d.wait_id=$1 AND d.decision_revision=e.answer_revision AND e.state NOT IN ('delivered','continued'))",
    ).bind(wait).fetch_one(conn).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Key {
    pub decision: Uuid,
    pub revision: i64,
}

struct Evaluation {
    key: Key,
    attempt: Uuid,
    task: Uuid,
    workspace: Uuid,
    project: Uuid,
    report: Uuid,
    reviewed_report: Uuid,
    delivery_kind: Option<String>,
    stopped: bool,
    parked: bool,
    state: String,
    holder: Option<Uuid>,
    answer: String,
    action: Action,
}

struct Evidence {
    kind: String,
    receipt_id: Uuid,
    commit_oid: String,
    passed: bool,
    recorded_at_ms: i64,
    valid_until_ms: Option<i64>,
    failure_id: Option<Uuid>,
}

impl Evidence {
    fn receipt<'a>(&'a self, result: &'a ResultLink) -> evaluator::Receipt<'a> {
        evaluator::Receipt {
            id: self.receipt_id,
            result,
            commit: &self.commit_oid,
        }
    }
}

fn verdict(row: &sqlx::postgres::PgRow) -> Verdict {
    let chosen: Option<String> = row.get("selected_option_id");
    let action = questions::shape(row)
        .options
        .and_then(|options| {
            options
                .into_iter()
                .find(|o| Some(&o.option_id) == chosen.as_ref())
        })
        .and_then(|option| option.checkpoint_action);
    match (action, row.get::<Option<&str>, _>("comment_outcome")) {
        (Some(CheckpointAction::Approve), _) | (None, Some("approved")) => Verdict::Approved,
        (Some(CheckpointAction::RequestChanges), _) | (None, Some("changes_requested")) => {
            Verdict::ChangesRequested
        }
        (None, _) if chosen.is_none() => match comment_intent(row.get("answer")) {
            CommentIntent::Approves
                if matches!(
                    row.get::<&str, _>("answer")
                        .trim()
                        .trim_end_matches(['.', '!'])
                        .to_ascii_lowercase()
                        .as_str(),
                    "approve" | "approved" | "signed off" | "lgtm" | "looks good to me"
                ) =>
            {
                Verdict::Approved
            }
            CommentIntent::RequestsChanges => Verdict::ChangesRequested,
            _ => Verdict::MoreWork,
        },
        _ => Verdict::MoreWork,
    }
}

async fn load_locked(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    key: Key,
    commit: Option<&str>,
) -> Result<Option<Evaluation>, AppError> {
    let row = sqlx::query(include_str!("recovery/evaluation.sql"))
        .bind(key.decision)
        .bind(key.revision)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?;
    let Some(row) = row else { return Ok(None) };
    let attempt: Uuid = row.get("attempt_id");
    let task = row.get("task_id");
    let holder: Option<Uuid> = row.get("holder");
    let workspace = row.get("workspace_id");
    let project = row.get("project_id");
    let report = row.get("current_report");
    let current = ResultLink {
        result_id: row.get("current_result"),
        revision: row.get("current_revision"),
    };
    let reviewed = ResultLink {
        result_id: row.get("reviewed_result"),
        revision: row.get("reviewed_revision"),
    };
    let wait_id: Uuid = row.get("wait_id");
    let parked = if row.get::<bool, _>("parked") && holder == Some(attempt) {
        crate::agent_access::waits::checkpoint_continuation(tx, wait_id)
            .await
            .map_err(|_| AppError::Internal)?
    } else {
        None
    };
    let now = crate::execution::api::now(state);

    let claim = match holder {
        Some(attempt_id) => Claim::Held {
            attempt_id,
            parked: parked.as_ref(),
        },
        None if row.get::<bool, _>("released") && row.get::<bool, _>("latest") => {
            Claim::Released(Released {
                attempt_id: attempt,
                // The immutable release is keyed by its predecessor.
                release_id: attempt,
                failure_id: report,
                failed_at_ms: row.get::<i64, _>("failed_at_ms") as u64,
                continuation_requested: row.get("continuation_requested"),
                admission_available: continuation_available(tx, task, project, attempt, now)
                    .await?,
            })
        }
        None => Claim::Unknown,
    };
    let receipts = sqlx::query(
        "SELECT DISTINCT ON (kind) kind,receipt_id,commit_oid,passed,recorded_at_ms,valid_until_ms,failure_id
         FROM checkpoint_evidence_receipts WHERE report_id=$1 AND report_revision=$2
         ORDER BY kind,recorded_at_ms DESC,receipt_id",
    )
    .bind(report)
    .bind(&current.revision)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    let receipts: Vec<_> = receipts
        .iter()
        .map(|row| Evidence {
            kind: row.get("kind"),
            receipt_id: row.get("receipt_id"),
            commit_oid: row.get("commit_oid"),
            passed: row.get("passed"),
            recorded_at_ms: row.get("recorded_at_ms"),
            valid_until_ms: row.get("valid_until_ms"),
            failure_id: row.get("failure_id"),
        })
        .collect();
    let get = |kind: &str| receipts.iter().find(|r| r.kind == kind);
    let commit = commit
        .or_else(|| {
            get(if holder.is_some() {
                "walkthrough"
            } else {
                "failure_resolution"
            })
            .map(|r| r.commit_oid.as_str())
        })
        .unwrap_or_default();
    let action = evaluator::evaluate(
        claim,
        Decision {
            revision: DecisionRevision::new(key.decision, key.revision as u64),
            attempt_id: attempt,
            wait_id,
            verdict: verdict(&row),
            binding: Binding::Exact(&reviewed),
        },
        evaluator::Revision {
            link: &current,
            commit,
            walkthrough: get("walkthrough")
                .filter(|r| r.passed && r.recorded_at_ms as u64 <= now)
                .map(|r| r.receipt(&current)),
            ci: get("ci").and_then(|r| {
                Some(evaluator::Ci {
                    receipt: r.receipt(&current),
                    required_checks_passed: r.passed,
                    checked_at_ms: r.recorded_at_ms as u64,
                    valid_until_ms: r.valid_until_ms? as u64,
                })
            }),
        },
        get("failure_resolution")
            .filter(|r| r.passed)
            .and_then(|r| {
                Some(evaluator::Resolution {
                    receipt: r.receipt(&current),
                    failure_id: r.failure_id?,
                    recorded_at_ms: r.recorded_at_ms as u64,
                })
            }),
        now,
    );
    Ok(Some(Evaluation {
        key,
        task,
        attempt,
        workspace,
        project,
        report,
        holder,
        reviewed_report: row.get("reviewed_report"),
        delivery_kind: row.get("delivery_kind"),
        stopped: row.get("stopped"),
        parked: parked.is_some(),
        action,
        answer: row.get("answer"),
        state: row.get("evaluation_state"),
    }))
}

async fn continuation_available(
    tx: &mut Transaction<'_, Postgres>,
    task: Uuid,
    project: Uuid,
    attempt: Uuid,
    now: u64,
) -> Result<bool, AppError> {
    let assessment = replacement::assess_checkpoint_continuation(tx, task, now).await?;
    if !assessment
        .replacement()
        .is_some_and(|r| !r.needs_release && r.predecessor == attempt)
    {
        return Ok(false);
    }
    let revision: Option<i64> = sqlx::query_scalar(
        "SELECT revision FROM project_execution_bindings WHERE project_id=$1 AND binding->>'enabled'='true' FOR SHARE",
    ).bind(project).fetch_optional(&mut **tx).await.map_err(db)?;
    let Some(revision) = revision else {
        return Ok(false);
    };
    aq_profiled_state::replacement_sql::pinned_binding_current(&mut **tx, attempt, revision as u64)
        .await
        .map_err(|_| AppError::Internal)
}

/// Called by the completion owner with the result, authority and settlement
/// rows locked. The evidence is sampled again against its actual retained head.
pub(crate) async fn settlement_evidence(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    key: Key,
    result: &results::RecordedResult,
    head: &str,
) -> Result<Option<serde_json::Value>, AppError> {
    let Some(e) = load_locked(state, tx, key, Some(head)).await? else {
        return Ok(None);
    };
    if e.state != "pending"
        || e.report != result.report.report_id
        || e.attempt != result.report.binding.attempt_id
        || e.task != result.spec.task.task_id
        || e.workspace != result.spec.task.workspace_id
        || e.project != result.spec.lifecycle.project_id
    {
        return Ok(None);
    }
    let Action::GuardedSettlement {
        fence,
        walkthrough_id,
        ci_id,
    } = e.action
    else {
        return Ok(None);
    };
    Ok(Some(serde_json::json!({
        "decision_id": key.decision, "answer_revision": key.revision,
        "result": fence.result, "walkthrough_id": walkthrough_id, "ci_id": ci_id,
    })))
}

async fn set_state(
    conn: &mut PgConnection,
    key: Key,
    from: &str,
    to: &str,
) -> Result<(), AppError> {
    sqlx::query("UPDATE checkpoint_evaluations SET state=$4 WHERE decision_id=$1 AND answer_revision=$2 AND state=$3")
        .bind(key.decision).bind(key.revision).bind(from).bind(to)
        .execute(conn).await.map_err(db)?;
    Ok(())
}

pub(crate) async fn confirmed(conn: &mut PgConnection, key: Key) -> Result<(), AppError> {
    set_state(conn, key, "pending", "dependents").await
}

async fn route_review(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    e: &Evaluation,
    reason: Review,
) -> Result<(), AppError> {
    let operation = Uuid::new_v5(&e.key.decision, b"checkpoint-recovery-review");
    let body = format!(
        "Review checkpoint answer {} revision {} for task {}. Reason: {reason:?}. Current report: {}.",
        e.key.decision, e.key.revision, e.task, e.report,
    );
    if reason == Review::ChangesRequested && e.holder.is_some() && (!e.stopped || e.parked) {
        if e.delivery_kind.as_deref() == Some("task_mail")
            || (e.holder == Some(e.attempt) && e.delivery_kind.as_deref() == Some("wait"))
        {
            return set_state(tx, e.key, "pending", "delivered").await;
        }
        use crate::agent_access::messaging::{self, Recipient, Send};
        messaging::question_send_in_tx(
            tx,
            Send {
                operation_id: operation,
                message_id: Uuid::new_v5(&operation, b"message"),
                thread_id: e.key.decision,
                recipient: Recipient::Task {
                    workspace_id: e.workspace,
                    project_id: e.project,
                    task_id: e.task,
                },
                body: format!("{body}\n\n{}", e.answer),
            },
            crate::execution::api::now(state),
        )
        .await
        .map_err(|_| AppError::Internal)?;
        return set_state(tx, e.key, "pending", "delivered").await;
    } else {
        supervisor_conversation::system_message_with_operation(
            tx,
            Some(e.project),
            &body,
            crate::execution::api::now(state),
            operation,
        )
        .await?;
    }
    set_state(tx, e.key, "pending", "review").await
}

async fn evaluate_one(
    state: &AppState,
    key: Key,
    task: Uuid,
    attempt: Uuid,
) -> Result<(), AppError> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    aq_profiled_state::replacement_sql::lock_release(&mut tx, task, attempt)
        .await
        .map_err(db)?;
    let Some(e) = load_locked(state, &mut tx, key, None).await? else {
        return Ok(());
    };
    if e.state == "pending" {
        // Keep an in-flight Graph effect recoverable after its approving
        // evidence expires or the report head changes. The owner may only
        // resend after checking current evidence again.
        let in_flight: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM profiled_auto_settlements WHERE report_id=$1 AND disposition='possible'
             AND evidence#>>'{checkpoint,decision_id}'=$2::uuid::text
             AND evidence#>>'{checkpoint,answer_revision}'=$3::bigint::text)",
        ).bind(e.reviewed_report).bind(key.decision).bind(key.revision).fetch_one(&mut *tx).await.map_err(db)?;
        if in_flight || matches!(e.action, Action::GuardedSettlement { .. }) {
            let report = if in_flight {
                e.reviewed_report
            } else {
                e.report
            };
            tx.rollback().await.map_err(db)?;
            Box::pin(settlement::complete_checkpoint(state, key, report)).await?;
        } else {
            apply(state, &mut tx, &e).await?;
            tx.commit().await.map_err(db)?;
        }
    } else {
        tx.rollback().await.map_err(db)?;
    }
    follow_dependents(state, &e).await
}

async fn apply(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    e: &Evaluation,
) -> Result<(), AppError> {
    match e.action {
        Action::Review { reason, .. } => route_review(state, tx, e, reason).await?,
        Action::Wait(Wait::AttemptChanged) => {
            route_review(state, tx, e, Review::SupersededRevision).await?
        }
        Action::WakeParked { .. } => {
            // The existing wait reconciler reads the committed answer and
            // admits the parked continuation through its ordinary guards.
            set_state(tx, e.key, "pending", "delivered").await?;
        }
        Action::Wait(Wait::NoParkedQuestion)
            if !e.stopped && e.delivery_kind.as_deref() == Some("wait") =>
        {
            set_state(tx, e.key, "pending", "delivered").await?;
        }
        Action::RequestContinuation {
            operation_id,
            release_id,
            resolution_id,
            ..
        } => {
            let r = results::load_locked(state, tx, e.report).await?;
            let head = settlement::checkpoint_source(tx, &r).await?;
            let resolved_commit: String = sqlx::query_scalar(
                "SELECT commit_oid FROM checkpoint_evidence_receipts WHERE receipt_id=$1",
            )
            .bind(resolution_id)
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?;
            if !r.is_current_report_head || head.as_deref() != Some(resolved_commit.as_str()) {
                return Ok(());
            }
            sqlx::query(
                "INSERT INTO checkpoint_continuation_requests
                (predecessor,operation_id,decision_id,answer_revision,release_id,resolution_id)
                VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT (predecessor) DO NOTHING",
            )
            .bind(e.attempt)
            .bind(operation_id)
            .bind(e.key.decision)
            .bind(e.key.revision)
            .bind(release_id)
            .bind(resolution_id)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
            set_state(tx, e.key, "pending", "continued").await?;
        }
        Action::Wait(Wait::ContinuationAlreadyRequested) => {
            set_state(tx, e.key, "pending", "continued").await?;
        }
        _ => {}
    }
    Ok(())
}

async fn follow_dependents(state: &AppState, e: &Evaluation) -> Result<(), AppError> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let outstanding: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM checkpoint_evaluations WHERE decision_id=$1 AND answer_revision=$2
         AND state='dependents' FOR UPDATE SKIP LOCKED",
    )
    .bind(e.key.decision)
    .bind(e.key.revision)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if outstanding.is_some() {
        crate::agent_access::human::offer_waits::after_completion(state, e.workspace, e.task)
            .await?;
        set_state(&mut tx, e.key, "dependents", "settled").await?;
    }
    tx.commit().await.map_err(db)?;
    Ok(())
}

#[derive(Default)]
<<<<<<< HEAD
pub(crate) struct Sweep {
    after: Option<Uuid>,
}

impl Sweep {
    pub(crate) async fn tick(&mut self, state: &AppState) -> Result<(), AppError> {
=======
pub struct Sweep {
    after: Option<Uuid>,
    projects: Vec<Uuid>,
}

impl Sweep {
    pub async fn tick(&mut self, state: &AppState) -> Result<(), AppError> {
>>>>>>> refs/remotes/central/main
        let pool = &state.store.pool;
        if state.agent_access.is_none()
            || !available(&mut *pool.acquire().await.map_err(db)?)
                .await
                .map_err(db)?
        {
            return Ok(());
        }
<<<<<<< HEAD
=======
        let mut projects = state.config.checkpoint_recovery_projects.clone();
        projects.sort_unstable();
        projects.dedup();
        if self.projects != projects {
            // A cursor belongs to its filter: newly included projects may have
            // pending decisions before the previous filter's high-water mark.
            self.after = None;
            self.projects = projects;
        }
>>>>>>> refs/remotes/central/main
        let batch: Vec<(Uuid,i64,Uuid,Uuid)> = sqlx::query_as(
            "SELECT e.decision_id,e.answer_revision,e.task_id,d.attempt_id FROM checkpoint_evaluations e
             JOIN question_decisions d USING(decision_id)
             JOIN execution_attempts a ON a.attempt_id=d.attempt_id AND a.kind='profiled_v1'
             WHERE e.state IN ('pending','dependents') AND ($1::uuid IS NULL OR e.decision_id>$1)
<<<<<<< HEAD
             ORDER BY e.decision_id LIMIT 16",
        ).bind(self.after).fetch_all(pool).await.map_err(db)?;
=======
               AND (cardinality($2::uuid[])=0 OR EXISTS(
                   SELECT FROM profiled_launches l WHERE l.attempt_id=a.attempt_id
                   AND (l.execution_spec#>>'{lifecycle,project_id}')::uuid=ANY($2)))
             ORDER BY e.decision_id LIMIT 16",
        ).bind(self.after).bind(&self.projects).fetch_all(pool).await.map_err(db)?;
>>>>>>> refs/remotes/central/main
        self.after = batch.last().map(|r| r.0);
        let mut result = Ok(());
        for (decision, revision, task, attempt) in batch {
            if let Err(error) = Box::pin(evaluate_one(
                state,
                Key { decision, revision },
                task,
                attempt,
            ))
            .await
            {
                tracing::debug!(%decision, ?error, "checkpoint evaluation deferred");
                result = Err(error);
            }
        }
        result
    }
}
