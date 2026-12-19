//! `attempt.source_handoff.show` and `attempt.source_handoff.dispose` (task a7c3e1d2).
//!
//! A stopped attempt whose worker receipt recovery was refused with
//! `digest_mismatch` can never replay its sealed receipts, so its source
//! custody stays pending and the attempt holds its task. `show` reports the
//! refusal, the central digests and the worker's sealed digests (kept by the
//! receipt inventory when it refused), and the handoff. `dispose` lets the owner
//! or an authorized supervisor record a verified source disposition: the
//! report says the checkout is unchanged (`no_changes`), or the task ref in
//! AQ Git holds the given head (`retained_source`). The disposition becomes
//! the attempt's retained-source receipt. The report, stop and effect receipts
//! stay as they are; the ordinary replacement owner then releases the claim,
//! so the lineage continues and no retained result is abandoned.
//!
//! Task 796aa6a6: a no-change attempt never pushes source, so its receipt can
//! also be missing after a recovery that *completed* (`recovered` or
//! `already_complete`, no refusal). `no_changes` then answers that recovery
//! too, but only when the report says the checkout is unchanged and AQ Git
//! confirms the task ref still holds the grant's prepared head. Every other
//! case keeps a typed blocker.
use super::super::{receipt_inventory, replacement, results, settlement};
use super::db;
use crate::{AppState, admin_api::ApiJson, authz::RequireOwner, error::AppError};
use aq_profiled_state::Retention;
use aq_profiled_state::replacement::Assessment;
use aq_profiled_state::result_reads::{lock_hot_state, lock_settlement, save_hot_state};
use axum::{
    Json,
    extract::{Path, State},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row, postgres::PgRow};
use uuid::Uuid;

/// The only receipt recovery refusal this command resolves.
pub const REFUSAL: &str = "digest_mismatch";
/// Worker statuses of a completed recovery that replayed or found nothing to replay.
const COMPLETED: [&str; 2] = ["recovered", "already_complete"];

/// Which newest recovery a disposition can answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Basis {
    /// Refused with `digest_mismatch`: either disposition, as verified.
    DigestMismatch,
    /// Completed without refusal: only `no_changes` with the prepared head in AQ Git.
    CompletedUnchanged,
}

fn basis(recovery: Option<&PgRow>) -> Option<Basis> {
    let r = recovery?;
    let result = r.get::<Option<Value>, _>("result")?;
    let refusal = r.get::<Option<String>, _>("refusal");
    if refusal.as_deref() == Some(REFUSAL) {
        return Some(Basis::DigestMismatch);
    }
    (result["ok"] == true
        && refusal.is_none()
        && r.get::<Option<String>, _>("unavailable_reason").is_none()
        && result["details"]["status"]
            .as_str()
            .is_some_and(|s| COMPLETED.contains(&s)))
    .then_some(Basis::CompletedUnchanged)
}

/// For a completed recovery: whether AQ Git shows the task ref at the prepared head.
fn prepared_head_blocker(facts: &PgRow, task_ref: Option<&Option<String>>) -> Option<&'static str> {
    let prepared = facts.get::<Option<String>, _>("prepared_head");
    match task_ref {
        None => Some("task_ref_unconfirmed"),
        Some(head) if prepared.is_some() && *head == prepared => None,
        Some(_) => Some("task_ref_not_at_prepared_head"),
    }
}
const RECEIPT_PREFIX: &str = "aq.source-handoff-disposition/";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// The current report says the checkout is unchanged: no source to keep.
    NoChanges,
    /// AQ Git confirms the attempt's task ref at `git_head`.
    RetainedSource,
}
impl Disposition {
    fn name(self) -> &'static str {
        match self {
            Self::NoChanges => "no_changes",
            Self::RetainedSource => "retained_source",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub operation_id: Uuid,
    /// The refused `worker.receipt_recovery.request` this disposition answers.
    pub recovery_operation_id: Uuid,
    /// The attempt's current report, as `show` names it.
    pub report_id: Uuid,
    pub disposition: Disposition,
    /// Required for `retained_source`: the head the task ref must still hold.
    #[serde(default)]
    pub git_head: Option<String>,
    pub reason: String,
}

fn conflict(why: &str) -> AppError {
    AppError::Conflict(format!("source handoff disposition refused: {why}"))
}

const FACTS: &str = "SELECT a.task_id,a.node_id,a.holds_task,c.released AS compute_released,
    h.state#>>'{stop,kind}' AS stop,h.state#>>'{retention,kind}' AS retention,
    h.state#>>'{effects,kind}' AS effects,head.report_id,
    COALESCE(g.lease,g.base) AS prepared_head
 FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
 JOIN profiled_authority_hot h USING(attempt_id)
 LEFT JOIN delivery_git_grants g USING(attempt_id)
 LEFT JOIN execution_attempt_compute c USING(attempt_id)
 LEFT JOIN profiled_result_heads head USING(attempt_id)
 WHERE a.attempt_id=$1 AND a.kind='profiled_v1'
   AND l.execution_spec#>>'{lifecycle,project_id}'=$2::uuid::text";

// The newest receipt recovery for the exact original assignment, as
// recovery/source_handoff.sql classifies it for the recovery notice.
const RECOVERY: &str = "SELECT w.operation_id,w.requested_at_ms,w.received_at_ms,w.result,
    w.unavailable_reason,w.result#>>'{details,refusal}' AS refusal
 FROM worker_receipt_recoveries w
 JOIN execution_attempt_slots s ON s.attempt_id=$1 AND s.node_id=w.node_id
 JOIN profiled_launches l ON l.attempt_id=s.attempt_id
 WHERE w.project_id=$2 AND w.target->>'expected_attempt_id'=$1::uuid::text
   AND w.target->>'node_id'=w.node_id::text AND w.target->>'slot'=s.slot::text
   AND l.launch_binding#>>'{session,node_id}'=w.node_id::text
   AND l.launch_binding#>>'{session,boot_id}'=w.target->>'boot_id'
   AND l.launch_binding->>'assignment_generation'=w.target->>'expected_generation'
 ORDER BY w.requested_at_ms DESC,w.operation_id DESC LIMIT 1";

async fn facts(conn: &mut PgConnection, project: Uuid, attempt: Uuid) -> Result<PgRow, AppError> {
    sqlx::query(FACTS)
        .bind(attempt)
        .bind(project)
        .fetch_optional(conn)
        .await
        .map_err(db)?
        .ok_or_else(|| AppError::NotFound("profiled attempt not found in this project".into()))
}

async fn recovery(
    conn: &mut PgConnection,
    project: Uuid,
    attempt: Uuid,
) -> Result<Option<PgRow>, AppError> {
    sqlx::query(RECOVERY)
        .bind(attempt)
        .bind(project)
        .fetch_optional(conn)
        .await
        .map_err(db)
}

/// What still prevents a disposition, from the attempt's current facts.
/// `task_ref` is AQ Git's answer, checked only against a completed recovery.
fn blockers(
    facts: &PgRow,
    basis: Option<Basis>,
    task_ref: Option<&Option<String>>,
) -> Vec<&'static str> {
    let mut out = Vec::new();
    if !facts.get::<bool, _>("holds_task") {
        out.push("claim_released");
    }
    match basis {
        None => out.push("no_eligible_recovery"),
        Some(Basis::CompletedUnchanged) => out.extend(prepared_head_blocker(facts, task_ref)),
        Some(Basis::DigestMismatch) => {}
    }
    if facts.get::<Option<Uuid>, _>("report_id").is_none() {
        out.push("no_report");
    }
    if facts.get::<Option<String>, _>("stop").as_deref() != Some("stopped") {
        out.push("stop_unverified");
    }
    if facts.get::<Option<bool>, _>("compute_released") != Some(true) {
        out.push("compute_held");
    }
    if facts.get::<Option<String>, _>("effects").as_deref() != Some("quiescent") {
        out.push("effects_not_quiescent");
    }
    if facts.get::<Option<String>, _>("retention").as_deref() == Some("retained") {
        out.push("source_already_retained");
    }
    out
}

/// Read-only. Never releases, retries or decides anything.
pub async fn show(state: &AppState, project: Uuid, attempt: Uuid) -> Result<Value, AppError> {
    let mut conn = state.store.pool.acquire().await.map_err(db)?;
    let facts = facts(&mut conn, project, attempt).await?;
    let node: Uuid = facts.get("node_id");
    let recovery = recovery(&mut conn, project, attempt).await?;
    let refusal = recovery
        .as_ref()
        .and_then(|r| r.get::<Option<String>, _>("refusal"));
    let basis = basis(recovery.as_ref());
    let recovery_view = recovery.as_ref().map(|r| {
        let result = r.get::<Option<Value>, _>("result");
        json!({
            "operation_id": r.get::<Uuid, _>("operation_id"),
            "status": match (&result, r.get::<Option<String>, _>("unavailable_reason")) {
                (Some(v), _) if v["ok"] == true => "completed",
                (Some(_), _) => "refused",
                (None, Some(_)) => "unavailable",
                (None, None) => "pending",
            },
            "refusal": refusal,
            "worker_status": result.as_ref().map(|v| v["details"]["status"].clone()),
            "handoff": result.as_ref().map(|v| v["details"]["handoff"].clone()),
            "requested_at_ms": r.get::<i64, _>("requested_at_ms"),
            "received_at_ms": r.get::<Option<i64>, _>("received_at_ms"),
        })
    });
    let expected = receipt_inventory::expected_digests(&mut conn, node, attempt).await?;
    let observed: Option<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('node_id',node_id,'boot_id',boot_id,'generation',generation,
            'expected',evidence->'expected','observed',evidence->'observed',
            'differs',evidence->'differs','first_seen_at_ms',first_seen_at_ms,
            'recorded_at_ms',recorded_at_ms)
         FROM receipt_inventory_mismatches WHERE attempt_id=$1 AND node_id=$2",
    )
    .bind(attempt)
    .bind(node)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db)?;
    let disposition: Option<Value> =
        sqlx::query_scalar("SELECT receipt FROM source_handoff_dispositions WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db)?;
    drop(conn);
    let socket = state
        .source_retention
        .as_deref()
        .map(|r| r.config.git_socket.as_path());
    let head = aq_delivery::git_grant::granted_ref_head(&state.store.pool, socket, attempt).await;
    let mut blockers = blockers(&facts, basis, head.as_ref());
    let unchanged = expected
        .as_ref()
        .is_some_and(|e| e["result"]["no_changes"] == true);
    if basis == Some(Basis::CompletedUnchanged) && !unchanged {
        blockers.push("report_not_unchanged");
    }
    let open = blockers.is_empty() && disposition.is_none();
    Ok(json!({
        "project_id": project,
        "attempt_id": attempt,
        "task_id": facts.get::<Uuid, _>("task_id"),
        "node_id": node,
        "holds_task": facts.get::<bool, _>("holds_task"),
        "compute_released": facts.get::<Option<bool>, _>("compute_released"),
        "stop": facts.get::<Option<String>, _>("stop"),
        "source": facts.get::<Option<String>, _>("retention"),
        "effects": facts.get::<Option<String>, _>("effects"),
        "report_id": facts.get::<Option<Uuid>, _>("report_id"),
        "recovery": recovery_view,
        // `expected` is the server's current record; `inventory` is the worker's
        // sealed outbox as of its last refused comparison (null if none was kept).
        "digests": {"expected": expected, "inventory": observed},
        "git": {"task_ref_checked": head.is_some(), "task_ref_head": head.flatten(),
            "prepared_head": facts.get::<Option<String>, _>("prepared_head")},
        "disposition": disposition,
        "blockers": blockers,
        "eligible": {
            "no_changes": open && unchanged,
            "retained_source": open && basis == Some(Basis::DigestMismatch),
        },
    }))
}

/// Record the disposition, then let the ordinary replacement owner release the claim.
/// Repeating the same operation returns the same receipt and retries the release.
pub async fn dispose(
    state: &AppState,
    actor: &crate::store::User,
    project: Uuid,
    attempt: Uuid,
    request: &Request,
) -> Result<Value, AppError> {
    if attempt.is_nil()
        || request.operation_id.is_nil()
        || request.recovery_operation_id.is_nil()
        || request.report_id.is_nil()
        || request.reason.trim().is_empty()
        || request.reason.chars().count() > 4096
        || request.git_head.as_deref().is_some_and(|h| {
            h.len() != 40
                || !h
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        || (request.disposition == Disposition::RetainedSource) != request.git_head.is_some()
    {
        return Err(AppError::BadRequest(
            "invalid source handoff disposition: retained_source needs git_head (40 lowercase hex); no_changes takes none".into(),
        ));
    }
    let actor = settlement::actor::ActorPin::observe(state, actor).await?;
    let mut task = None;
    if let Some(receipt) = replay(state, project, attempt, request, actor.id()).await? {
        task = receipt["task_id"].as_str().and_then(|t| t.parse().ok());
        let release = release(state, attempt, task.ok_or(AppError::Internal)?).await?;
        return Ok(json!({"disposition": receipt, "release": release}));
    }
    // Ask AQ Git before taking locks; the locked write records what it said.
    let socket = state
        .source_retention
        .as_deref()
        .map(|r| r.config.git_socket.as_path());
    let observed =
        aq_delivery::git_grant::granted_ref_head(&state.store.pool, socket, attempt).await;
    let task_ref = if let Some(head) = &request.git_head {
        match &observed {
            Some(Some(current)) if current == head => Some(current.clone()),
            Some(_) => return Err(conflict("the task ref does not hold git_head")),
            None => return Err(conflict("AQ Git could not confirm the task ref")),
        }
    } else {
        None
    };
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    sqlx::query(
        "SELECT set_config('lock_timeout','2s',true),set_config('statement_timeout','5s',true)",
    )
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    let r = results::load_locked(state, &mut tx, request.report_id).await?;
    if r.report.binding.attempt_id != attempt || !r.is_current_report_head {
        return Err(conflict("report_id is not the attempt's current report"));
    }
    lock_settlement(&mut tx, request.report_id)
        .await
        .map_err(db)?;
    actor.fence(&mut tx).await?;
    let before = facts(&mut tx, project, attempt).await?;
    task.get_or_insert(before.get::<Uuid, _>("task_id"));
    let latest = recovery(&mut tx, project, attempt).await?;
    let basis = basis(
        latest
            .as_ref()
            .filter(|r| r.get::<Uuid, _>("operation_id") == request.recovery_operation_id),
    );
    match basis {
        Some(Basis::DigestMismatch) => {}
        Some(Basis::CompletedUnchanged) if request.disposition == Disposition::NoChanges => {}
        Some(Basis::CompletedUnchanged) => {
            return Err(conflict(
                "a completed receipt recovery admits only no_changes; retained_source needs a digest_mismatch refusal",
            ));
        }
        None => {
            return Err(conflict(
                "recovery_operation_id is not the newest receipt recovery of this assignment, refused with digest_mismatch or completed without refusal",
            ));
        }
    }
    // Ordinary reconciliation first: a recovered source or a changed effect
    // ledger is recorded by its own owner and never overridden here.
    let reconciled = settlement::refresh_stopped_facts_locked(&mut tx, &r).await?;
    if reconciled.source_retained {
        tx.commit().await.map_err(db)?;
        return Err(conflict(
            "source custody is already established; no disposition is needed",
        ));
    }
    let now = facts(&mut tx, project, attempt).await?;
    let blocked = blockers(&now, basis, observed.as_ref());
    if let Some(first) = blocked.first() {
        return Err(conflict(first));
    }
    if request.disposition == Disposition::NoChanges
        && !aq_delivery::git_grant::reports_no_changes(&r.report)
    {
        return Err(conflict(
            "the current report does not say the checkout is unchanged",
        ));
    }
    let mut hot = lock_hot_state(&mut tx, attempt).await.map_err(db)?;
    if !hot.stop.known_stopped() {
        return Err(conflict("stop_unverified"));
    }
    let inventory: Option<Value> = sqlx::query_scalar(
        "SELECT evidence FROM receipt_inventory_mismatches WHERE attempt_id=$1 AND node_id=$2",
    )
    .bind(attempt)
    .bind(now.get::<Uuid, _>("node_id"))
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let recorded_at_ms = (state.clock)().timestamp_millis();
    let mut evidence = json!({
        "report": r.receipt_artifact, "stopped": r.receipt.stopped_receipt,
        "recovery_operation_id": request.recovery_operation_id, "refusal": REFUSAL,
        "disposition": request.disposition.name(), "git_head": task_ref,
        "inventory": inventory, "actor_id": actor.id(), "reason": request.reason,
    });
    // A completed recovery is answered by the prepared head AQ Git confirmed.
    if basis == Some(Basis::CompletedUnchanged) {
        evidence["refusal"] = Value::Null;
        evidence["recovery"] = json!("completed");
        evidence["prepared_head"] = json!(now.get::<Option<String>, _>("prepared_head"));
        evidence["task_ref_head"] = json!(observed.flatten());
    }
    let id = format!("{RECEIPT_PREFIX}{}", request.operation_id);
    hot.retention = Retention::Retained {
        receipt: settlement::evidence_reference(id, &evidence)?,
    };
    hot.validate_against(&r.report.binding)
        .map_err(|_| AppError::Internal)?;
    save_hot_state(&mut tx, attempt, &hot).await.map_err(db)?;
    let receipt = json!({
        "operation_id": request.operation_id, "attempt_id": attempt,
        "task_id": now.get::<Uuid, _>("task_id"), "project_id": project,
        "report_id": request.report_id,
        "recovery_operation_id": request.recovery_operation_id,
        "actor_id": actor.id(), "disposition": request.disposition.name(),
        "git_head": request.git_head, "reason": request.reason,
        "retention_receipt": match &hot.retention {
            Retention::Retained { receipt } => json!(receipt),
            _ => Value::Null,
        },
        "recorded_at_ms": recorded_at_ms,
    });
    sqlx::query(
        "INSERT INTO source_handoff_dispositions(attempt_id,operation_id,task_id,report_id,
            recovery_operation_id,actor_id,disposition,reason,receipt,recorded_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
    )
    .bind(attempt)
    .bind(request.operation_id)
    .bind(now.get::<Uuid, _>("task_id"))
    .bind(request.report_id)
    .bind(request.recovery_operation_id)
    .bind(actor.id())
    .bind(request.disposition.name())
    .bind(&request.reason)
    .bind(&receipt)
    .bind(recorded_at_ms)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    tracing::info!(%attempt, operation = %request.operation_id, disposition = request.disposition.name(),
        actor = %actor.id(), "source handoff disposition recorded");
    let release = release(state, attempt, task.ok_or(AppError::Internal)?).await?;
    Ok(json!({"disposition": receipt, "release": release}))
}

async fn replay(
    state: &AppState,
    project: Uuid,
    attempt: Uuid,
    request: &Request,
    actor: Uuid,
) -> Result<Option<Value>, AppError> {
    let old: Vec<Value> = sqlx::query_scalar(
        "SELECT receipt FROM source_handoff_dispositions WHERE attempt_id=$1 OR operation_id=$2",
    )
    .bind(attempt)
    .bind(request.operation_id)
    .fetch_all(&state.store.pool)
    .await
    .map_err(db)?;
    let Some(receipt) = old.first() else {
        return Ok(None);
    };
    let same = old.len() == 1
        && receipt["project_id"] == json!(project)
        && receipt["attempt_id"] == json!(attempt)
        && receipt["operation_id"] == json!(request.operation_id)
        && receipt["recovery_operation_id"] == json!(request.recovery_operation_id)
        && receipt["report_id"] == json!(request.report_id)
        && receipt["disposition"] == request.disposition.name()
        && receipt["git_head"] == json!(request.git_head)
        && receipt["reason"] == json!(request.reason)
        && receipt["actor_id"] == json!(actor);
    if !same {
        return Err(conflict(
            "this attempt or operation already has a different disposition",
        ));
    }
    Ok(Some(receipt.clone()))
}

/// The replacement owner decides; a remaining hold is reported, not overridden.
async fn release(state: &AppState, attempt: Uuid, task: Uuid) -> Result<Value, AppError> {
    let holds: bool =
        sqlx::query_scalar("SELECT holds_task FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&state.store.pool)
            .await
            .map_err(db)?;
    if !holds {
        return Ok(json!({"state": "released"}));
    }
    let now = u64::try_from((state.clock)().timestamp_millis()).map_err(|_| AppError::Internal)?;
    Ok(match replacement::assess_task(state, task, now).await? {
        Assessment::Replace(r) if r.predecessor == attempt => {
            match replacement::release(state, task, &r).await {
                Ok(()) => json!({"state": "released"}),
                Err(AppError::Conflict(why)) => json!({"state": "held", "blocker": why}),
                Err(error) => return Err(error),
            }
        }
        Assessment::Blocked(code) => json!({"state": "held", "blocker": code}),
        _ => json!({"state": "held", "blocker": "replacement_not_admitted"}),
    })
}

pub(super) async fn read(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path((project, attempt)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, AppError> {
    Ok(Json(show(&state, project, attempt).await?))
}

pub(super) async fn write(
    State(state): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Path((project, attempt)): Path<(Uuid, Uuid)>,
    ApiJson(request): ApiJson<Request>,
) -> Result<Json<Value>, AppError> {
    Ok(Json(
        dispose(&state, &actor, project, attempt, &request).await?,
    ))
}
