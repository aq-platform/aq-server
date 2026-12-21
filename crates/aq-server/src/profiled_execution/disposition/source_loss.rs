//! `attempt.dispose_source_loss`: the owner's guarded disposition of a stopped attempt that never
//! reported a result and whose source may be lost.
//!
//! `attempt.abandon` records a reason and the stop and ends the lineage, but proves nothing about
//! the attempt's source or effects. This disposition is keyed to the original assignment (attempt
//! ID and assignment generation) and its stop receipt. It is recorded only after the server has
//! checked, under the same node -> attempt/hot locks as abandonment, results and settlement, that:
//!
//! - the attempt is a held, stopped attempt with a verified stop receipt, no result report and
//!   no accepted or prepared settlement (`source_unavailable` covers reported results);
//! - the enrolled worker that ran it reported, with its node credential, that it holds no local
//!   copy of the attempt's source ([`crate::profiled_execution::source_custody`]);
//! - no source transfer is in flight, and central custody holds nothing of the attempt's own
//!   work: no retained transfer or confirmed checkpoint, no retained source, and its aq-git task
//!   branch (if it has one) is still where its lease left it;
//! - its effect ledger, read again here and independently of the source checks, is reconciled:
//!   every AQ operation of the attempt is final.
//!
//! Material anywhere takes precedence: recovery, not loss, is the answer when it exists, so those
//! refusals come before missing evidence and effects. Every refusal is typed and writes nothing.
//!
//! On success exactly one receipt is recorded, in `profiled_stopped_dispositions` with the
//! evidence embedded, and the claim is released in the same transaction, so the receipt exists
//! before any fresh admission. The stop receipt, the attempt, its hot state and its launch
//! binding are left unchanged, and no retained material is deleted. Replays return the same
//! receipt.
use super::{ActorPin, Receipt, db, refuse_abandoned_retries};
use crate::{
    AppState,
    error::AppError,
    profiled_execution::{
        source_custody::{LocalCustody, hex64},
        stopped_settlement::{self, Branch},
    },
    store::User,
};
use aq_admission::{ArtifactRef, LaunchBinding};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

pub const KIND: &str = "stopped_source_lost";
/// The worker's absence report must be at most this old when the disposition is recorded.
pub const LOCAL_EVIDENCE_MAX_AGE_MS: i64 = 3_600_000;
/// An upload updated this recently may still complete.
const TRANSFER_GRACE_MS: i64 = 300_000;
/// Leaves room in the 8192-byte receipt for the embedded evidence.
const MAX_REASON_BYTES: usize = 2048;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub operation_id: Uuid,
    /// The original assignment generation of the attempt's launch binding.
    pub assignment_generation: u64,
    /// Hex SHA-256 of the attempt's recorded stop receipt.
    pub stop_receipt_digest: String,
    pub reason: String,
}

/// What the server verified, embedded in the disposition receipt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    /// Always [`KIND`].
    pub kind: String,
    pub assignment_generation: u64,
    pub local_custody: LocalAbsence,
    pub central_custody: CentralAbsence,
    /// The reconciled effects receipt (`aq.stopped-effects/<attempt>`).
    pub effects: ArtifactRef,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LocalAbsence {
    pub node_id: Uuid,
    pub boot_id: Uuid,
    pub operation_id: Uuid,
    pub request_digest: String,
    pub observed_at_ms: i64,
    pub recorded_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CentralAbsence {
    /// `not_git_granted` or `task_branch_at_lease`.
    pub aq_git: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

/// Typed refusals, in the order they are checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The attempt already has a disposition (another operation or kind).
    AlreadyDisposed,
    /// The operation ID was used for another attempt or request.
    OperationConflict,
    /// Not a held attempt with a verified stop receipt.
    NotStopped,
    /// A result was reported; `source_unavailable` owns that case.
    ResultReported,
    /// Accepted, prepared or confirmed settlement, completion or indeterminate delivery.
    Settled,
    AssignmentMismatch,
    StopReceiptMismatch,
    /// The worker reported that it still holds the attempt's source: recover it.
    LocalCustodyPresent,
    /// A source upload or import is still in flight.
    SourceTransferInFlight,
    /// The server already holds retained source for the attempt: replace it instead.
    SourceRetained,
    /// Central custody holds the attempt's work (retained transfer, confirmed checkpoint
    /// or a moved aq-git task branch): recover it.
    CentralCustodyPresent,
    /// aq-git could not be read, so central absence is unproven.
    CentralCustodyUnverified,
    /// No local custody report from the attempt's worker.
    LocalAbsenceUnproven,
    /// The newest absence report is older than [`LOCAL_EVIDENCE_MAX_AGE_MS`].
    LocalAbsenceStale,
    /// An effect operation is in flight, unknown or inconsistent.
    EffectsUnresolved,
}
impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::AlreadyDisposed => "source_loss_already_disposed",
            Self::OperationConflict => "source_loss_operation_conflict",
            Self::NotStopped => "source_loss_not_stopped",
            Self::ResultReported => "source_loss_result_reported",
            Self::Settled => "source_loss_settled",
            Self::AssignmentMismatch => "source_loss_assignment_mismatch",
            Self::StopReceiptMismatch => "source_loss_stop_receipt_mismatch",
            Self::LocalCustodyPresent => "source_loss_local_custody_present",
            Self::SourceTransferInFlight => "source_loss_transfer_in_flight",
            Self::SourceRetained => "source_loss_source_retained",
            Self::CentralCustodyPresent => "source_loss_central_custody_present",
            Self::CentralCustodyUnverified => "source_loss_central_custody_unverified",
            Self::LocalAbsenceUnproven => "source_loss_local_absence_unproven",
            Self::LocalAbsenceStale => "source_loss_local_absence_stale",
            Self::EffectsUnresolved => "source_loss_effects_unresolved",
        }
    }
    fn detail(self) -> &'static str {
        match self {
            Self::AlreadyDisposed => "the attempt already has a disposition; read it",
            Self::OperationConflict => "use a new operation ID, or retry the recorded request",
            Self::NotStopped => "requires a held attempt with a verified stop receipt",
            Self::ResultReported => "the attempt reported a result; its source deadline settles it",
            Self::Settled => "the attempt is settled or its delivery is indeterminate",
            Self::AssignmentMismatch => {
                "name the attempt's original assignment generation (attempt.show)"
            }
            Self::StopReceiptMismatch => "name the digest of the attempt's recorded stop receipt",
            Self::LocalCustodyPresent => {
                "the worker still holds the attempt's source; recover it from the worker"
            }
            Self::SourceTransferInFlight => "a source upload or import is in flight; retry later",
            Self::SourceRetained => {
                "the server holds retained source for this attempt; replace it with task.retry"
            }
            Self::CentralCustodyPresent => {
                "central custody holds the attempt's work; recover it from aq-git"
            }
            Self::CentralCustodyUnverified => "aq-git could not be read; retry later",
            Self::LocalAbsenceUnproven => {
                "the attempt's enrolled worker has not reported local source absence"
            }
            Self::LocalAbsenceStale => {
                "the worker's absence report is too old; have it report again"
            }
            Self::EffectsUnresolved => {
                "an effect of the attempt is in flight or its outcome is unknown"
            }
        }
    }
}
impl From<Refusal> for AppError {
    fn from(r: Refusal) -> Self {
        AppError::SourceLossRefused(r.code(), r.detail().into())
    }
}

/// See the module comment. Dependency failures stay within the refusal contract, as for
/// abandonment.
pub async fn dispose(
    state: &AppState,
    actor: &User,
    attempt: Uuid,
    request: &Request,
) -> Result<Receipt, AppError> {
    dispose_inner(state, actor, attempt, request)
        .await
        .map_err(|error| {
            if matches!(error, AppError::Internal) {
                tracing::error!(?error, "stopped source-loss disposition dependency failure");
                AppError::Conflict(
                    "stopped source-loss disposition unavailable; retry the same operation".into(),
                )
            } else {
                error
            }
        })
}

fn replay(
    old: &[Value],
    attempt: Uuid,
    request: &Request,
    actor: Uuid,
) -> Result<Receipt, AppError> {
    let receipts = old
        .iter()
        .map(|v| serde_json::from_value::<Receipt>(v.clone()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| AppError::Internal)?;
    let [receipt] = receipts.as_slice() else {
        return Err(Refusal::OperationConflict.into());
    };
    if receipt.attempt_id != attempt {
        return Err(Refusal::OperationConflict.into());
    }
    let same = receipt.operation_id == request.operation_id
        && receipt.reason == request.reason
        && receipt.actor_id == actor
        && receipt.stop_receipt_digest == request.stop_receipt_digest
        && receipt
            .source_loss
            .as_ref()
            .is_some_and(|e| e.assignment_generation == request.assignment_generation);
    if same {
        Ok(receipt.clone())
    } else if receipt.operation_id == request.operation_id {
        Err(Refusal::OperationConflict.into())
    } else {
        Err(Refusal::AlreadyDisposed.into())
    }
}

enum Local {
    Missing,
    Present,
    Stale,
    Absent(LocalAbsence),
}

enum Central {
    Absent(CentralAbsence),
    Present,
    Unverified,
}

async fn dispose_inner(
    state: &AppState,
    actor: &User,
    attempt: Uuid,
    request: &Request,
) -> Result<Receipt, AppError> {
    if attempt.is_nil()
        || request.operation_id.is_nil()
        || request.assignment_generation == 0
        || request.assignment_generation > i64::MAX as u64
        || !hex64(&request.stop_receipt_digest)
        || request.reason.trim().is_empty()
        || request.reason.len() > MAX_REASON_BYTES
    {
        return Err(AppError::BadRequest(
            "invalid source-loss disposition identity, assignment, stop receipt or reason".into(),
        ));
    }
    let actor = ActorPin::observe(state, actor).await?;
    let node: Uuid = sqlx::query_scalar(
        "SELECT node_id FROM execution_attempts WHERE attempt_id=$1 AND kind='profiled_v1'",
    )
    .bind(attempt)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(db)?
    .ok_or_else(|| AppError::NotFound("profiled attempt not found".into()))?;
    // aq-git is read before any lock is taken; no SQL connection crosses remote I/O.
    let branch = stopped_settlement::read_branch(state, attempt).await?;
    let now = (state.clock)().timestamp_millis();
    if now <= 0 {
        return Err(AppError::Internal);
    }
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    for sql in [
        "SET LOCAL lock_timeout='2s'",
        "SET LOCAL statement_timeout='5s'",
    ] {
        sqlx::query(sql).execute(&mut *tx).await.map_err(db)?;
    }
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR KEY SHARE")
        .bind(node)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
    // The same operation key as abandonment: one operation ID names one disposition.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("aq.stopped-disposition:{}", request.operation_id))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let row = sqlx::query(
        "SELECT a.task_id,a.holds_task,l.launch_binding,h.state
         FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         JOIN profiled_launches l USING(attempt_id)
         WHERE a.attempt_id=$1 FOR UPDATE OF a,h",
    )
    .bind(attempt)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .ok_or(Refusal::NotStopped)?;
    actor.fence(&mut tx).await?;
    let old: Vec<Value> = sqlx::query_scalar(
        "SELECT receipt FROM profiled_stopped_dispositions WHERE attempt_id=$1 OR operation_id=$2",
    )
    .bind(attempt)
    .bind(request.operation_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    if !old.is_empty() {
        let receipt = replay(&old, attempt, request, actor.id())?;
        tx.commit().await.map_err(db)?;
        return Ok(receipt);
    }

    // A held, stopped attempt: its hot stop is the recorded Stopped receipt.
    let hot: Value = row.get("state");
    let stop: Option<String> = sqlx::query_scalar(
        "SELECT encode(sha256(receipt_bytes),'hex') FROM profiled_stopped_receipts WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let stopped = row.get::<bool, _>("holds_task")
        && hot["status"] == "finished"
        && hot["stop"]["kind"] == "stopped"
        && stop.is_some()
        && hot["stop"]["receipt"]["digest"].as_str() == stop.as_deref();
    let Some(stop) = stop.filter(|_| stopped) else {
        return Err(Refusal::NotStopped.into());
    };
    let reported: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_result_reports WHERE attempt_id=$1)
             OR EXISTS(SELECT 1 FROM profiled_result_heads WHERE attempt_id=$1)",
    )
    .bind(attempt)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if reported {
        return Err(Refusal::ResultReported.into());
    }
    let unsettled: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM profiled_settlement_evaluations WHERE attempt_id=$1 AND disposition='accepted') AND NOT EXISTS(SELECT 1 FROM profiled_task_completions WHERE attempt_id=$1) AND NOT EXISTS(SELECT 1 FROM profiled_auto_settlements WHERE attempt_id=$1 AND disposition IN ('prepared','possible','confirmed')) AND NOT EXISTS(SELECT 1 FROM profiled_delivery_evidence WHERE attempt_id=$1 AND state='indeterminate')")
        .bind(attempt).fetch_one(&mut *tx).await.map_err(db)?;
    if !unsettled {
        return Err(Refusal::Settled.into());
    }

    // Keyed to the original assignment and its stop receipt.
    let binding: LaunchBinding =
        serde_json::from_value(row.get("launch_binding")).map_err(|_| AppError::Internal)?;
    if binding.attempt_id != attempt
        || binding.assignment_generation != request.assignment_generation
    {
        return Err(Refusal::AssignmentMismatch.into());
    }
    if stop != request.stop_receipt_digest {
        return Err(Refusal::StopReceiptMismatch.into());
    }

    // Recoverable material anywhere comes first.
    let local = local_locked(&mut tx, attempt, node, request, now).await?;
    if matches!(local, Local::Present) {
        return Err(Refusal::LocalCustodyPresent.into());
    }
    let transfers: (bool, bool) = sqlx::query_as(
        "SELECT
           EXISTS(SELECT 1 FROM source_transfers WHERE attempt_id=$1
             AND (state='import_pending' OR (state='uploading' AND (dispatch_intent
                  OR updated_at > now() - make_interval(secs => $2::double precision / 1000))))),
           EXISTS(SELECT 1 FROM source_transfers WHERE attempt_id=$1 AND state='retained')",
    )
    .bind(attempt)
    .bind(TRANSFER_GRACE_MS as f64)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if transfers.0 {
        return Err(Refusal::SourceTransferInFlight.into());
    }
    if hot["retention"]["kind"] == "retained" {
        return Err(Refusal::SourceRetained.into());
    }
    if transfers.1 {
        return Err(Refusal::CentralCustodyPresent.into());
    }
    let central = match central(branch) {
        Central::Present => return Err(Refusal::CentralCustodyPresent.into()),
        Central::Unverified => return Err(Refusal::CentralCustodyUnverified.into()),
        Central::Absent(central) => central,
    };
    let local = match local {
        Local::Missing => return Err(Refusal::LocalAbsenceUnproven.into()),
        Local::Stale => return Err(Refusal::LocalAbsenceStale.into()),
        Local::Present => return Err(Refusal::LocalCustodyPresent.into()),
        Local::Absent(local) => local,
    };

    // Effects, reconciled independently of the source checks from the attempt's own ledger.
    let stop_ref: ArtifactRef =
        serde_json::from_value(hot["stop"]["receipt"].clone()).map_err(|_| AppError::Internal)?;
    let (effects, effects_receipt, _) =
        stopped_settlement::effects_locked(&mut tx, attempt, &stop_ref).await?;
    let effects = match (effects, effects_receipt) {
        ("reconciled", Some(receipt)) => receipt,
        _ => return Err(Refusal::EffectsUnresolved.into()),
    };

    let receipt = Receipt {
        operation_id: request.operation_id,
        attempt_id: attempt,
        task_id: row.get("task_id"),
        actor_id: actor.id(),
        disposition: "abandoned".into(),
        reason: request.reason.clone(),
        stop_receipt_digest: stop,
        recorded_at_ms: now,
        source_loss: Some(Evidence {
            kind: KIND.into(),
            assignment_generation: request.assignment_generation,
            local_custody: local,
            central_custody: central,
            effects,
        }),
    };
    sqlx::query("SELECT set_config('aq.stopped_disposition_owner','1',true)")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query("INSERT INTO profiled_stopped_dispositions(attempt_id,task_id,operation_id,actor_id,receipt) VALUES($1,$2,$3,$4,$5)")
        .bind(attempt).bind(receipt.task_id).bind(request.operation_id).bind(actor.id())
        .bind(json!(receipt)).execute(&mut *tx).await.map_err(db)?;
    // The receipt and the released claim commit together, before any fresh admission.
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    // The stop already revoked the agent credential; close it only if it is somehow live.
    sqlx::query("UPDATE agent_launch_bindings SET revoked=true,credential_verifier=NULL,credential_expires_at_ms=NULL,credential_version=credential_version+1,authority_revision=authority_revision+1 WHERE attempt_id=$1 AND (NOT revoked OR credential_verifier IS NOT NULL)")
        .bind(attempt).execute(&mut *tx).await.map_err(db)?;
    refuse_abandoned_retries(&mut tx, attempt, (state.clock)()).await?;
    tx.commit().await.map_err(db)?;
    tracing::warn!(%attempt, task = %receipt.task_id, "stopped attempt disposed as source lost; lineage ended");
    Ok(receipt)
}

/// The newest local custody report of the attempt's own node for this assignment and stop.
async fn local_locked(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    node: Uuid,
    request: &Request,
    now: i64,
) -> Result<Local, AppError> {
    let row = sqlx::query(
        "SELECT boot_id,operation_id,request_digest,local_custody,recorded_at_ms,
                (receipt->>'observed_at_ms')::bigint AS observed_at_ms
         FROM profiled_stopped_source_custody
         WHERE attempt_id=$1 AND node_id=$2 AND assignment_generation=$3 AND stop_receipt_digest=$4
         ORDER BY recorded_at_ms DESC,operation_id DESC LIMIT 1",
    )
    .bind(attempt)
    .bind(node)
    .bind(request.assignment_generation as i64)
    .bind(&request.stop_receipt_digest)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let Some(row) = row else {
        return Ok(Local::Missing);
    };
    if row.get::<String, _>("local_custody") != LocalCustody::Absent.as_str() {
        return Ok(Local::Present);
    }
    let recorded_at_ms: i64 = row.get("recorded_at_ms");
    if recorded_at_ms < now.saturating_sub(LOCAL_EVIDENCE_MAX_AGE_MS) {
        return Ok(Local::Stale);
    }
    Ok(Local::Absent(LocalAbsence {
        node_id: node,
        boot_id: row.get("boot_id"),
        operation_id: row.get("operation_id"),
        request_digest: row.get("request_digest"),
        observed_at_ms: row.get::<Option<i64>, _>("observed_at_ms").unwrap_or(0),
        recorded_at_ms,
    }))
}

/// The attempt's aq-git task branch, read before any lock: central custody holds the
/// attempt's work when the branch moved from its lease. Retained transfers and confirmed
/// checkpoints (`source_transfers` in state `retained`) are refused before this is read.
fn central(branch: Option<Branch>) -> Central {
    let Some(branch) = branch else {
        return Central::Absent(CentralAbsence {
            aq_git: "not_git_granted".into(),
            task_ref: None,
            head: None,
        });
    };
    match branch.head {
        Ok(head) if head == branch.lease => Central::Absent(CentralAbsence {
            aq_git: "task_branch_at_lease".into(),
            task_ref: Some(branch.task_ref),
            head,
        }),
        Ok(_) => Central::Present,
        Err(_) => Central::Unverified,
    }
}
