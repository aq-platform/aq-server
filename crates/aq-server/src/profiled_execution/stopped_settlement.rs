//! Settlement of a stopped attempt that never reported a result.
//!
//! A worker can stop an attempt (a verified Stopped receipt) and then free its
//! slot without reporting a result: an interrupted run, a run whose report was
//! lost, or a launch refused because a required service was unavailable. No
//! result means none of the result-driven owners runs, so the attempt kept
//! effects `unknown` and retention `pending` for good. Held-slot diagnosis
//! cannot reach a freed slot, so before this owner existed only an owner
//! abandonment ended it, losing the lineage and its unretained work.
//!
//! This owner settles such an attempt from server-owned facts once the worker
//! no longer holds its slot (a fresh slot report without it, or a newer boot),
//! once its report is [`REPORT_OVERDUE_MS`] overdue, or at once for a launch
//! refused before its harness started:
//!
//! - **effects**: always terminal. `reconciled` when every AQ Graph operation of
//!   the attempt is final at its dispatch owner (mail commits with its mailbox
//!   operation and is never in flight). `unrecoverable` when an operation's
//!   outcome is unknown or its row is inconsistent: the receipt names those
//!   operations, and a successor never re-dispatches them (each keeps its own
//!   idempotency key). An operation still queued or dispatching is left to its
//!   dispatch owner and read again on the next pass. A launch refused for a
//!   required service with no operation and no mail is `launch_refused`.
//! - **source**: the newest server-confirmed checkpoint the worker retained
//!   (pushed before it freed the slot); else, for a Git-granted attempt, its
//!   task branch in aq-git (moved: retained at its head; unmoved: the unpushed
//!   work is given up and the branch is retained where the lease left it); else
//!   the attempt's own verified input export. When none is available the
//!   reason is recorded as the source disposition and retention stays pending.
//!
//! Every outcome is recorded in `stopped_attempt_settlements` with its
//! evidence, which `worker.hold_diagnosis` and `attempt.show` read. It never
//! releases the claim, completes the task or touches Graph: B4's replacement
//! owner re-assesses everything under its locks, so `task.retry` and ordinary
//! scheduling replace the attempt without an abandonment.
use super::closure::settlement::{reference, source_receipt_locked};
use crate::{
    AppState,
    error::AppError,
    execution::{
        authority::hot::HotState,
        profiled::{Effects, Retention, Status, Stop},
    },
};
use aq_admission::{ArtifactRef, LaunchBinding, execution_spec::ProfiledExecutionSpec};
use aq_delivery::commands::{GitTarget, SocketGit};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

/// A stopped attempt whose slot is still reported held (or never reported) has
/// this long after its Stopped receipt to report a result before it is settled.
pub const REPORT_OVERDUE_MS: u64 = 1_800_000;
/// A checkpoint import updated this recently may still be retained.
const IMPORT_GRACE_MS: i64 = 300_000;
const PAGE: i64 = 8;
const MAX_OPERATIONS: i64 = super::settlement::effects::MAX_OPERATIONS as i64;
const MAX_INSPECTION_BYTES: i64 = super::settlement::effects::MAX_INSPECTION_BYTES as i64;

/// Receipt id prefixes of the effects dispositions this owner writes.
pub const EFFECTS_RECONCILED: &str = "aq.stopped-effects/";
pub const EFFECTS_UNRECOVERABLE: &str = "aq.effects-unrecoverable/";
pub const EFFECTS_LAUNCH_REFUSED: &str = "aq.launch-refused-effects/";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Settlement {
    /// Effects and source are both settled; B4 can replace the attempt.
    Settled,
    /// Something was recorded, but a fact is still missing (named in the row).
    Partial,
    /// Nothing changed (already settled, or the missing fact is still missing).
    Unchanged,
    /// Not this owner's attempt, or not due yet; the code says why.
    NotDue(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Trigger {
    SlotFreed,
    ReportOverdue,
    LaunchRefused,
}
impl Trigger {
    fn name(self) -> &'static str {
        match self {
            Self::SlotFreed => "slot_freed",
            Self::ReportOverdue => "report_overdue",
            Self::LaunchRefused => "launch_refused",
        }
    }
}

fn db(error: sqlx::Error) -> AppError {
    tracing::debug!(%error, "stopped attempt settlement storage failure");
    AppError::UpdatesUnavailable("stopped attempt settlement unavailable".into())
}
fn internal<E: std::fmt::Debug>(error: E) -> AppError {
    tracing::debug!(?error, "stopped attempt settlement fact unreadable");
    AppError::Internal
}
fn now_ms(state: &AppState) -> Result<u64, AppError> {
    u64::try_from((state.clock)().timestamp_millis())
        .ok()
        .filter(|now| *now > 0)
        .ok_or(AppError::Internal)
}

/// Held attempts with a server-verified stop, no result and an unsettled
/// effects or source fact, in attempt order after `after`. The cursor is
/// disposable; [`settle`] re-checks everything under its locks.
pub async fn candidates(
    state: &AppState,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<Uuid>, AppError> {
    sqlx::query_scalar(
        "SELECT a.attempt_id FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         WHERE a.holds_task AND a.kind='profiled_v1' AND h.state->>'status'='finished'
           AND h.state#>>'{stop,kind}'='stopped'
           AND (h.state#>>'{effects,kind}' IS DISTINCT FROM 'quiescent'
             OR h.state#>>'{retention,kind}' IS DISTINCT FROM 'retained')
           AND EXISTS(SELECT 1 FROM profiled_stopped_receipts s WHERE s.attempt_id=a.attempt_id)
           AND NOT EXISTS(SELECT 1 FROM profiled_result_reports r WHERE r.attempt_id=a.attempt_id)
           AND ($1::uuid IS NULL OR a.attempt_id>$1)
         ORDER BY a.attempt_id LIMIT $2",
    )
    .bind(after)
    .bind(limit)
    .fetch_all(&state.store.pool)
    .await
    .map_err(db)
}

/// Disposable keyset cursor for the housekeeping loop.
#[derive(Default)]
pub struct Sweep {
    after: Option<Uuid>,
}
impl Sweep {
    pub async fn tick(&mut self, state: &AppState) -> Result<super::expiry::Progress, AppError> {
        let attempts = candidates(state, self.after, PAGE).await?;
        if attempts.is_empty() {
            self.after = None;
            return Ok(Default::default());
        }
        let mut progress = super::expiry::Progress::default();
        for attempt in attempts {
            self.after = Some(attempt);
            progress.inspected += 1;
            match settle(state, attempt).await {
                Ok(Settlement::Settled) => {
                    tracing::info!(%attempt, "stopped attempt without a result settled: effects terminal, source retained");
                    progress.closed += 1;
                }
                Ok(Settlement::Partial) => {
                    tracing::info!(%attempt, "stopped attempt without a result partly settled");
                    progress.closed += 1;
                }
                Ok(Settlement::NotDue(why)) => {
                    tracing::debug!(%attempt, why, "stopped attempt not yet due for settlement")
                }
                Ok(Settlement::Unchanged) => {}
                Err(error) => {
                    tracing::debug!(%attempt, ?error, "stopped attempt settlement deferred");
                    progress.refused += 1;
                }
            }
        }
        Ok(progress)
    }
}

/// The attempt's task-branch custody, read from aq-git before any lock is
/// taken (no SQL connection crosses remote I/O).
pub(crate) struct Branch {
    pub(crate) task_ref: String,
    pub(crate) lease: Option<String>,
    pub(crate) head: Result<Option<String>, &'static str>,
}

pub(crate) async fn read_branch(
    state: &AppState,
    attempt: Uuid,
) -> Result<Option<Branch>, AppError> {
    let Some(row) = sqlx::query(
        "SELECT g.repository_id,g.task_ref,g.lease,
                (l.execution_spec#>>'{source,repository_binding_generation}')::bigint AS generation
         FROM delivery_git_grants g JOIN profiled_launches l USING(attempt_id) WHERE g.attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(db)?
    else {
        return Ok(None);
    };
    let (task_ref, lease): (String, Option<String>) = (row.get("task_ref"), row.get("lease"));
    let generation = row
        .get::<Option<i64>, _>("generation")
        .and_then(|g| u64::try_from(g).ok());
    let head = match (state.source_retention.as_ref(), generation) {
        (None, _) => Err("aq_git_unconfigured"),
        (_, None) => Err("task_branch_binding_unknown"),
        (Some(retention), Some(binding_generation)) => {
            let target = GitTarget {
                repository_id: row.get("repository_id"),
                binding_generation,
            };
            let git = SocketGit::new(&retention.config.git_socket);
            git.show_ref(&target, &task_ref).await.map_err(|error| {
                tracing::debug!(%attempt, ?error, "task branch unread; read again next pass");
                "task_branch_unread"
            })
        }
    };
    Ok(Some(Branch {
        task_ref,
        lease,
        head,
    }))
}

/// Settles one stopped attempt without a result (see the module comment).
pub async fn settle(state: &AppState, attempt: Uuid) -> Result<Settlement, AppError> {
    let pre: Option<(Uuid, Value)> = sqlx::query_as(
        "SELECT a.node_id,h.state FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         WHERE a.attempt_id=$1 AND a.kind='profiled_v1'",
    )
    .bind(attempt)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(db)?;
    let Some((node, hot)) = pre else {
        return Ok(Settlement::NotDue("not_a_profiled_attempt"));
    };
    let branch = if hot["retention"]["kind"] != "retained" {
        read_branch(state, attempt).await?
    } else {
        None
    };
    let now = now_ms(state)?;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    for sql in [
        "SET LOCAL lock_timeout='500ms'",
        "SET LOCAL statement_timeout='4s'",
    ] {
        sqlx::query(sql).execute(&mut *tx).await.map_err(db)?;
    }
    // Common node -> attempt/hot lock order.
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR KEY SHARE")
        .bind(node)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
    let row = sqlx::query(
        "SELECT a.task_id,a.holds_task,a.node_id,a.state->'offer'->'binding' AS binding,h.state
         FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         WHERE a.attempt_id=$1 FOR UPDATE OF a,h",
    )
    .bind(attempt)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let task: Uuid = row.get("task_id");
    let binding: LaunchBinding = serde_json::from_value(row.get("binding")).map_err(internal)?;
    let mut hot: HotState = serde_json::from_value(row.get("state")).map_err(internal)?;
    if row.get::<Uuid, _>("node_id") != node || binding.attempt_id != attempt {
        return Err(AppError::Internal);
    }
    let Some(stopped_at) = stop_proven_locked(&mut tx, attempt, &hot).await? else {
        return Ok(Settlement::NotDue("stop_not_proven"));
    };
    if !row.get::<bool, _>("holds_task") {
        return Ok(Settlement::NotDue("claim_released"));
    }
    let blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_result_reports WHERE attempt_id=$1)
             OR EXISTS(SELECT 1 FROM profiled_stopped_dispositions WHERE attempt_id=$1)",
    )
    .bind(attempt)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if blocked {
        // A reported result is settled by the result owners.
        return Ok(Settlement::NotDue("result_reported"));
    }
    let effects_settled = matches!(hot.effects, Effects::Quiescent { .. });
    let retained = matches!(hot.retention, Retention::Retained { .. });
    if effects_settled && retained {
        tx.commit().await.map_err(db)?;
        return Ok(Settlement::Unchanged);
    }
    let refused = launch_refused_locked(&mut tx, attempt).await?;
    let (trigger, slot) = match refused {
        Some(_) => (Trigger::LaunchRefused, json!(null)),
        None => match slot_freed_locked(&mut tx, attempt, node, &binding, now).await? {
            (true, slot) => (Trigger::SlotFreed, slot),
            (false, slot) if stopped_at.is_some_and(|at| now >= at + REPORT_OVERDUE_MS) => {
                (Trigger::ReportOverdue, slot)
            }
            (false, _) => {
                tx.commit().await.map_err(db)?;
                return Ok(Settlement::NotDue("slot_still_held"));
            }
        },
    };
    let stop = match &hot.stop {
        Stop::Stopped { receipt } => receipt.clone(),
        _ => return Err(AppError::Internal),
    };
    let mut changed = false;
    let mut evidence = json!({
        "attempt_id": attempt, "trigger": trigger.name(), "stopped": stop,
        "stopped_at_ms": stopped_at, "slot": slot, "observed_at_ms": now,
    });
    // Effects: always a terminal disposition unless an operation is still in flight.
    let effects_disposition = if effects_settled {
        effects_disposition(&hot.effects)
    } else {
        let (disposition, receipt, fact) = match &refused {
            Some(service) => {
                let fact = json!({"attempt_id": attempt, "graph_operations": 0,
                    "mailbox_operations": 0, "stopped": stop, "service_provisioning": service,
                    "disposition": "launch_refused"});
                let id = format!("{EFFECTS_LAUNCH_REFUSED}{attempt}");
                ("launch_refused", Some(reference(id, &fact)?), fact)
            }
            None => effects_locked(&mut tx, attempt, &stop).await?,
        };
        evidence["effects"] = fact;
        if let Some(receipt) = receipt {
            hot.effects = Effects::Quiescent { receipt };
            changed = true;
        }
        Some(disposition)
    };
    // Source: a retained checkpoint, the task branch or the input export.
    let source_disposition = if retained {
        Some("retained")
    } else {
        let (disposition, receipt, fact) =
            source_locked(&mut tx, (&binding, attempt), refused.is_some(), branch).await?;
        evidence["source"] = fact;
        if let Some(receipt) = receipt {
            hot.retention = Retention::Retained { receipt };
            changed = true;
        }
        Some(disposition)
    };
    if changed {
        hot.validate_against(&binding).map_err(internal)?;
        sqlx::query("UPDATE profiled_authority_hot SET state=$2 WHERE attempt_id=$1")
            .bind(attempt)
            .bind(serde_json::to_value(&hot).map_err(internal)?)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    record_locked(
        &mut tx,
        (attempt, task),
        trigger,
        (effects_disposition, source_disposition),
        &evidence,
        now,
    )
    .await?;
    tx.commit().await.map_err(db)?;
    let settled = matches!(hot.effects, Effects::Quiescent { .. })
        && matches!(hot.retention, Retention::Retained { .. });
    if changed {
        tracing::warn!(%attempt, %task, trigger = trigger.name(), effects = ?effects_disposition,
            source = ?source_disposition, "stopped attempt without a result settled by the server");
    }
    Ok(match (changed, settled) {
        (true, true) => Settlement::Settled,
        (true, false) => Settlement::Partial,
        (false, _) => Settlement::Unchanged,
    })
}

fn effects_disposition(effects: &Effects) -> Option<&'static str> {
    let Effects::Quiescent { receipt } = effects else {
        return None;
    };
    let id = receipt.id.as_str();
    Some(if id.starts_with(EFFECTS_UNRECOVERABLE) {
        "unrecoverable"
    } else if id.starts_with(EFFECTS_LAUNCH_REFUSED) {
        "launch_refused"
    } else {
        "reconciled"
    })
}

/// The verified stop of a finished attempt: its Stopped receipt is the hot
/// stop receipt. Returns the receipt's record time when it names one.
async fn stop_proven_locked(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    hot: &HotState,
) -> Result<Option<Option<u64>>, AppError> {
    let Stop::Stopped { receipt } = &hot.stop else {
        return Ok(None);
    };
    if hot.status != Status::Finished {
        return Ok(None);
    }
    let row: Option<(String, Option<i64>)> = sqlx::query_as(
        "SELECT encode(sha256(receipt_bytes),'hex'),
                (convert_from(receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint
         FROM profiled_stopped_receipts WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    Ok(match row {
        Some((digest, at)) if digest == receipt.digest.as_str() => {
            Some(at.and_then(|at| u64::try_from(at).ok()))
        }
        _ => None,
    })
}

/// The worker's recorded service evidence when the launch was refused for a
/// required service and the attempt made no AQ-mediated effect at all.
async fn launch_refused_locked(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
) -> Result<Option<Value>, AppError> {
    let evidence: Option<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('report',p.report,'recorded_at_ms',p.recorded_at_ms,
                'services',p.evidence->'services')
         FROM attempt_service_provisioning p WHERE p.attempt_id=$1
           AND EXISTS(SELECT 1 FROM jsonb_array_elements(p.evidence->'services') s
                      WHERE s->>'status'='unavailable' AND s->>'reason'=$2)
         ORDER BY p.recorded_at_ms LIMIT 1",
    )
    .bind(attempt)
    .bind(aq_admission::service_provisioning::REQUIRED_SERVICE_UNAVAILABLE)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let Some(evidence) = evidence else {
        return Ok(None);
    };
    let effects = aq_machine_control::closed_launch::effects_present(tx, attempt).await;
    Ok((!effects.map_err(crate::machine_api::mapped)?).then_some(evidence))
}

/// Whether the attempt's worker no longer holds its slot: a fresh slot report
/// of the node's current boot that does not list the slot, or a report from a
/// boot other than the attempt's (the worker process that ran it is gone).
async fn slot_freed_locked(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    node: Uuid,
    binding: &LaunchBinding,
    now: u64,
) -> Result<(bool, Value), AppError> {
    use aq_machine_control::slot_availability::{SlotAvailabilityState, latest};
    let slot: Option<i32> =
        sqlx::query_scalar("SELECT slot FROM execution_attempt_slots WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db)?;
    let observation = latest(tx, node, now)
        .await
        .map_err(crate::machine_api::mapped)?;
    let aq_admission::SessionIdentity::Remote { boot_id, .. } = binding.session else {
        return Ok((false, json!(null)));
    };
    let fresh = observation.state == SlotAvailabilityState::Fresh;
    let report = observation.report.as_ref().filter(|_| fresh);
    let (freed, reason) = match (slot, report) {
        (_, None) => (false, "fresh_slot_report_missing"),
        (_, Some(r)) if r.boot_id != boot_id => (true, "worker_boot_changed"),
        (None, Some(_)) => (false, "slot_unassigned"),
        (Some(slot), Some(r))
            if r.unavailable
                .iter()
                .any(|u| i64::from(u.slot) == i64::from(slot)) =>
        {
            (false, "slot_reported_held")
        }
        (Some(_), Some(_)) => (true, "slot_reported_free"),
    };
    Ok((
        freed,
        json!({"slot": slot, "report_state": observation.state, "report_age_ms": observation.age_ms,
            "report_observed_at_ms": report.map(|r| r.observed_at_ms), "reason": reason}),
    ))
}

/// The terminal effects disposition read from the attempt's own ledger:
/// (`disposition`, receipt when terminal, evidence).
pub(crate) async fn effects_locked(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    stop: &ArtifactRef,
) -> Result<(&'static str, Option<ArtifactRef>, Value), AppError> {
    let (count, bytes): (i64, i64) = sqlx::query_as(
        "SELECT count(*),COALESCE(sum(octet_length(to_jsonb(o)::text)),0)::bigint
         FROM agent_graph_operations o WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if count > MAX_OPERATIONS || bytes > MAX_INSPECTION_BYTES {
        // Bounded reads refuse rather than truncate; an operator settles this one.
        let fact = json!({"attempt_id": attempt, "graph_operations": count,
            "inspected_bytes": bytes, "stopped": stop, "disposition": "unrecoverable",
            "reason": "ledger_exceeds_inspection_bound"});
        let id = format!("{EFFECTS_UNRECOVERABLE}{attempt}");
        return Ok(("unrecoverable", Some(reference(id, &fact)?), fact));
    }
    let binding: Option<Value> =
        sqlx::query_scalar("SELECT binding FROM agent_launch_bindings WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db)?;
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(o) FROM agent_graph_operations o WHERE attempt_id=$1 ORDER BY operation_seq",
    )
    .bind(attempt)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    let mailed = match &binding {
        None => false,
        Some(binding) => {
            let key = aq_agent_api::digest(&json!({"kind": "session", "binding": binding}))
                .map_err(internal)?;
            sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM mailbox_operations WHERE sender_key=$1)",
            )
            .bind(key)
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?
        }
    };
    let (mut in_flight, mut unknown, mut invalid) = (Vec::new(), Vec::new(), Vec::new());
    for row in &rows {
        let operation = row["operation_id"].clone();
        let settled = match &binding {
            Some(binding) => aq_agent_api::operation_receipt::settled(row, binding),
            None => Err(aq_agent_api::InvalidContract),
        };
        match settled {
            Ok(true) => {}
            Ok(false) if row["phase"] == "unknown" => unknown.push(operation),
            Ok(false) => in_flight.push(operation),
            Err(_) => invalid.push(operation),
        }
    }
    let ledger = aq_agent_api::digest(&json!({"domain": "aq.stopped-attempt-effects-v1",
        "attempt_id": attempt, "binding": binding, "operations": rows, "mailbox_operation_exists": mailed}))
    .map_err(internal)?;
    let mut fact = json!({"attempt_id": attempt, "stopped": stop, "ledger": ledger,
        "graph_operations": rows.len(), "mailbox_operation_exists": mailed});
    if !in_flight.is_empty() {
        // Still owned by its dispatch owner, which finishes it; read again next pass.
        fact["disposition"] = json!("in_flight");
        fact["in_flight_operations"] = json!(in_flight);
        return Ok(("in_flight", None, fact));
    }
    let (disposition, prefix) = if unknown.is_empty() && invalid.is_empty() {
        ("reconciled", EFFECTS_RECONCILED)
    } else {
        fact["unknown_operations"] = json!(unknown);
        fact["inconsistent_operations"] = json!(invalid);
        fact["detail"] = json!(
            "These operations' outcomes cannot be established; a successor never re-dispatches them."
        );
        ("unrecoverable", EFFECTS_UNRECOVERABLE)
    };
    fact["disposition"] = json!(disposition);
    let receipt = reference(format!("{prefix}{attempt}"), &fact)?;
    Ok((disposition, Some(receipt), fact))
}

/// The source the attempt left: (`source_disposition`, receipt when retained, evidence).
async fn source_locked(
    tx: &mut Transaction<'_, Postgres>,
    (binding, attempt): (&LaunchBinding, Uuid),
    launch_refused: bool,
    branch: Option<Branch>,
) -> Result<(&'static str, Option<ArtifactRef>, Value), AppError> {
    let spec: ProfiledExecutionSpec = serde_json::from_value(
        sqlx::query_scalar::<_, Value>(
            "SELECT execution_spec FROM profiled_launches WHERE attempt_id=$1",
        )
        .bind(attempt)
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?,
    )
    .map_err(internal)?;
    // A checkpoint the worker retained before it freed the slot.
    let mut read = sqlx::Connection::begin(&mut **tx).await.map_err(db)?;
    let confirmed =
        crate::source_retention::latest_for_attempt_locked(&mut read, binding, &spec.source).await;
    match confirmed {
        Ok(Some(confirmed)) => {
            read.commit().await.map_err(db)?;
            let fact = json!({"source_disposition": "checkpoint_retained",
                "checkpoint": confirmed.manifest.checkpoint, "receipt_id": confirmed.receipt.receipt_id});
            let receipt = reference(
                format!("aq.git-import-receipt/{}", confirmed.receipt.receipt_id),
                &confirmed.acknowledgement,
            )?;
            return Ok(("checkpoint_retained", Some(receipt), fact));
        }
        Ok(None) => read.commit().await.map_err(db)?,
        Err(error) => {
            read.rollback().await.map_err(db)?;
            tracing::debug!(%attempt, ?error, "retained checkpoint unreadable");
        }
    }
    let importing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM source_transfers WHERE attempt_id=$1
           AND state IN ('uploading','import_pending')
           AND updated_at > now() - make_interval(secs => $2::double precision / 1000))",
    )
    .bind(attempt)
    .bind(IMPORT_GRACE_MS as f64)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if importing {
        let fact = json!({"source_disposition": "checkpoint_import_pending"});
        return Ok(("checkpoint_import_pending", None, fact));
    }
    if !launch_refused && let Some(branch) = branch {
        let unchanged = |head: &Option<String>| head == &branch.lease;
        return Ok(match branch.head {
            Ok(head) if !unchanged(&head) => {
                let fact = json!({"ref": branch.task_ref, "head": head});
                let receipt = reference(format!("aq.git-task-ref/{attempt}"), &fact)?;
                let mut shown = fact;
                shown["source_disposition"] = json!("task_branch_pushed");
                ("task_branch_pushed", Some(receipt), shown)
            }
            Ok(head) => {
                // No checkpoint reached the branch before the slot was freed: the
                // work since the lease is not retained, and a successor resumes
                // from the branch where the lease left it.
                let fact = json!({"ref": branch.task_ref, "head": head, "owed_push_given_up": true,
                    "reason": "no_checkpoint_before_slot_free"});
                let receipt = reference(format!("aq.git-task-ref/{attempt}"), &fact)?;
                let mut shown = fact;
                shown["source_disposition"] = json!("unpushed_work_not_retained");
                ("unpushed_work_not_retained", Some(receipt), shown)
            }
            Err(reason) => (
                "task_branch_unread",
                None,
                json!({"source_disposition": "task_branch_unread", "reason": reason, "ref": branch.task_ref}),
            ),
        });
    }
    // The attempt's own verified input export, as for a launch that never started.
    let mut read = sqlx::Connection::begin(&mut **tx).await.map_err(db)?;
    let export = source_receipt_locked(&mut read, attempt).await;
    let reason = if launch_refused {
        "launch_refused_before_harness"
    } else {
        "no_checkpoint_retained"
    };
    match export {
        Ok(receipt) => {
            read.commit().await.map_err(db)?;
            let fact = json!({"source_disposition": "input_export", "reason": reason,
                "receipt": receipt});
            Ok(("input_export", Some(receipt), fact))
        }
        Err(error) => {
            read.rollback().await.map_err(db)?;
            tracing::debug!(%attempt, ?error, "no verified input export to retain");
            Ok((
                "source_unavailable",
                None,
                json!({"source_disposition": "source_unavailable", "reason": reason,
                    "detail": "No retained checkpoint, task branch or verified input export is available for this attempt."}),
            ))
        }
    }
}

/// Upserts the attempt's row when its trigger or a disposition changed.
async fn record_locked(
    tx: &mut Transaction<'_, Postgres>,
    (attempt, task): (Uuid, Uuid),
    trigger: Trigger,
    (effects, source): (Option<&'static str>, Option<&'static str>),
    evidence: &Value,
    now: u64,
) -> Result<(), AppError> {
    let now = i64::try_from(now).map_err(internal)?;
    sqlx::query(
        "INSERT INTO stopped_attempt_settlements(attempt_id,task_id,trigger,effects_disposition,
            source_disposition,evidence,recorded_at_ms,updated_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$7)
         ON CONFLICT(attempt_id) DO UPDATE SET trigger=EXCLUDED.trigger,
            effects_disposition=EXCLUDED.effects_disposition,
            source_disposition=EXCLUDED.source_disposition,evidence=EXCLUDED.evidence,
            updated_at_ms=GREATEST(stopped_attempt_settlements.recorded_at_ms,EXCLUDED.updated_at_ms)
         WHERE (stopped_attempt_settlements.trigger,stopped_attempt_settlements.effects_disposition,
                stopped_attempt_settlements.source_disposition)
            IS DISTINCT FROM (EXCLUDED.trigger,EXCLUDED.effects_disposition,EXCLUDED.source_disposition)",
    )
    .bind(attempt)
    .bind(task)
    .bind(trigger.name())
    .bind(effects)
    .bind(source)
    .bind(evidence)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}
