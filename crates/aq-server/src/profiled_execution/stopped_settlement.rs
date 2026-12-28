//! Server settlement of a stopped attempt's effects and source custody.
//!
//! A worker can stop an attempt (a verified Stopped receipt) and then free its
//! slot without reporting a result: an interrupted run, a run whose report was
//! lost, or a launch refused because a required service was unavailable. No
//! result means none of the result-driven owners runs, so the attempt kept
//! effects `unknown` and retention `pending` for good. Held-slot diagnosis
//! cannot reach a freed slot, so before this owner existed only an owner
//! abandonment ended it, losing the lineage and its unretained work.
//!
//! A stopped attempt that did report a result can stay unsettled the same way.
//! The result-driven owners record effects and source only for some results
//! (reworked, delivered, launch failures, retries). Any other held result waited
//! for a worker effects receipt that no worker sends: aq-worker reads custody
//! from aq-git, and the legacy receipt-inventory route is gone (task 7d3c1e52).
//! This owner therefore also settles a stopped attempt whose current result
//! names no pending effect (`pending_effect_ids` is empty). It skips a result
//! that delivery has confirmed or is completing, and a result whose task
//! completion is recorded; those owners keep it.
//!
//! A verified stop, with or without a result, immediately reconciles the ledger.
//! The Stopped route runs that first pass before it acknowledges the stop
//! ([`settle_at_stop`]); the worker frees its slot only after the
//! acknowledgement, so effects known at the stop are recorded before the slot
//! release. An operation still in flight at the stop is recorded by the sweep
//! once its dispatch owner finishes it, whether or not the slot is free by then.
//! Each row's `recorded_at_ms` is when its current trigger was recorded, never
//! earlier than the evidence that trigger cites (`trigger_at_ms`).
//! A typed recovery blocker protects a worker that may still be
//! copying final work or reporting its result: neither an intermediate pushed
//! branch nor terminal custody confirmation ends that finishing interval.
//! That fallback is allowed once the worker
//! no longer holds its slot (a fresh slot report without it, or a newer boot),
//! at once when a slot report made after the stop gives a hold code (the worker
//! gave recovery up; [`WORKER_BUSY_CODES`] are the codes of one still at work),
//! once its report is overdue (Setting
//! `global.stall_limits.report_overdue_secs`; 0 for never), once its execution
//! deadline has passed (no fresh slot report or stop time is needed then), or
//! at once for a launch refused before its harness started:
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
//!   (pushed before it freed the slot); else the task branch head a reported
//!   result names and aq-git confirmed; else, for a Git-granted attempt, its
//!   task branch in aq-git (moved: retained at its head). A result head that
//!   delivery recorded as merged into main, or as the head of an open pull
//!   request, is custody too, even when the task branch is unmoved or deleted.
//!   An unmoved branch otherwise gives up the unpushed work and retains the
//!   branch where the lease left it. A branch that is missing with no such
//!   publication is recorded as `task_branch_missing`: the server reads aq-git
//!   again on each pass and the recovery owner is the server, not the worker.
//!   A branch aq-git does not show (`task_branch_unread`) or that stays missing
//!   for [`SOURCE_VERIFY_LIMIT_MS`] is recorded as `source_not_found`, a typed
//!   outcome owned by the project supervisor: retention stays pending (nothing
//!   is invented), aq-git is still read on each pass, and a result whose pushed
//!   head aq-git cannot confirm is then refused finally so its worker frees
//!   the slot (live 2026-12-25, after central aq-git was replaced).
//!   Without a Git grant the attempt's own verified input export is its source
//!   (for a reported result, only when the result changed nothing). When none
//!   is available the reason is recorded as the source disposition and
//!   retention stays pending.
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

/// The slot codes of a worker still at work on the stopped attempt's result or
/// source. Any other code is a hold: the worker waits for someone else.
const WORKER_BUSY_CODES: [&str; 2] = ["finishing_attempt", "recovery_retry"];
/// A checkpoint import updated this recently may still be retained.
const IMPORT_GRACE_MS: i64 = 300_000;
/// How long the task branch may stay unread or missing in aq-git before the
/// attempt's source is recorded as `source_not_found`.
pub const SOURCE_VERIFY_LIMIT_MS: u64 = 1_800_000;
/// The bound of the aq-git task-branch read, inside [`SETTLE_TIMEOUT`], so a
/// slow aq-git still leaves a recorded `task_branch_unread` pass.
const BRANCH_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);
/// The source dispositions of an unverified task branch, which the limit counts.
const UNVERIFIED: [&str; 3] = [
    "task_branch_unread",
    "task_branch_missing",
    "source_not_found",
];
const PAGE: i64 = 8;
/// The bound of one attempt's settlement within a sweep page.
const SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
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
    StopRecorded,
    SlotFreed,
    /// The worker reports the slot held by a code that waits for someone else.
    SlotHeld,
    ReportOverdue,
    /// The attempt's execution deadline passed: no grant lets its worker run,
    /// push or report a result any more, whatever its slot report says.
    DeadlineExpired,
    LaunchRefused,
}
impl Trigger {
    fn name(self) -> &'static str {
        match self {
            Self::StopRecorded => "stop_recorded",
            Self::SlotFreed => "slot_freed",
            Self::SlotHeld => "slot_held",
            Self::ReportOverdue => "report_overdue",
            Self::DeadlineExpired => "execution_deadline_expired",
            Self::LaunchRefused => "launch_refused",
        }
    }
}

/// One settlement pass: done, or due and still missing the aq-git read of the
/// task branch (taken outside any transaction, then the pass runs again).
enum Pass {
    Done(Settlement),
    ReadBranch { changed: bool },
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

/// Held attempts with a server-verified stop and an unsettled effects or source
/// fact, with no result or a result that no delivery or completion owner is
/// settling, in attempt order after `after`. The cursor is disposable;
/// [`settle`] re-checks everything under its locks.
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
           AND (EXISTS(SELECT 1 FROM profiled_stopped_receipts s WHERE s.attempt_id=a.attempt_id)
             OR EXISTS(SELECT 1 FROM lost_attempt_releases l WHERE l.attempt_id=a.attempt_id
                         AND h.state#>>'{stop,receipt,digest}'=l.receipt_digest))
           AND NOT EXISTS(SELECT 1 FROM profiled_stopped_dispositions d WHERE d.attempt_id=a.attempt_id)
           AND NOT EXISTS(SELECT 1 FROM profiled_task_completions c WHERE c.attempt_id=a.attempt_id)
           AND NOT EXISTS(SELECT 1 FROM profiled_result_heads rh JOIN profiled_auto_settlements x
                            USING(attempt_id,report_id)
                          WHERE rh.attempt_id=a.attempt_id
                            AND x.disposition IN ('confirmed','prepared','possible'))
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
            // Each attempt has its own bound, so one slow attempt (a lock wait
            // or an aq-git read) never keeps the rest of the page from settling.
            let settled = tokio::time::timeout(SETTLE_TIMEOUT, settle(state, attempt))
                .await
                .unwrap_or_else(|_| {
                    Err(AppError::UpdatesUnavailable(
                        "stopped attempt settlement timed out".into(),
                    ))
                });
            match settled {
                Ok(Settlement::Settled) => {
                    tracing::info!(%attempt, "stopped attempt settled: effects terminal, source retained");
                    progress.closed += 1;
                }
                Ok(Settlement::Partial) => {
                    tracing::info!(%attempt, "stopped attempt partly settled");
                    progress.closed += 1;
                }
                Ok(Settlement::NotDue(why)) => {
                    tracing::debug!(%attempt, why, "stopped attempt not yet due for settlement")
                }
                Ok(Settlement::Unchanged) => {}
                Err(error) => {
                    tracing::warn!(%attempt, ?error, "stopped attempt settlement deferred");
                    progress.refused += 1;
                }
            }
        }
        Ok(progress)
    }
}

/// The attempt's task-branch custody, read from aq-git before any lock is
/// taken (no SQL connection crosses remote I/O).
struct Branch {
    task_ref: String,
    lease: Option<String>,
    head: Result<Option<String>, &'static str>,
}

async fn read_branch(state: &AppState, attempt: Uuid) -> Result<Option<Branch>, AppError> {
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
        (Some(retention), Some(launched)) => {
            let repository_id = row.get("repository_id");
            let target = GitTarget {
                repository_id,
                binding_generation: aq_delivery::binding_refs::current(
                    &state.store.pool,
                    repository_id,
                    launched,
                )
                .await
                .map_err(db)?,
            };
            let git = SocketGit::new(&retention.config.git_socket);
            let read = tokio::time::timeout(BRANCH_READ_TIMEOUT, git.show_ref(&target, &task_ref));
            match read.await {
                Ok(Ok(head)) => Ok(head),
                Ok(Err(error)) => {
                    tracing::warn!(%attempt, code = %error.code, transient = error.transient,
                        "task branch unread in aq-git; read again next pass");
                    Err(if error.transient {
                        "aq_git_unavailable"
                    } else {
                        "aq_git_refused"
                    })
                }
                Err(_) => {
                    tracing::warn!(%attempt, "task branch read timed out; read again next pass");
                    Err("aq_git_timeout")
                }
            }
        }
    };
    Ok(Some(Branch {
        task_ref,
        lease,
        head,
    }))
}

/// Settles one stopped attempt, with no result or a result that names no
/// pending effect (see the module comment).
///
/// The aq-git read is remote I/O, so it runs outside the owner locks after
/// a first pass verifies that this owner may settle the attempt.
pub async fn settle(state: &AppState, attempt: Uuid) -> Result<Settlement, AppError> {
    let node: Option<Uuid> = sqlx::query_scalar(
        "SELECT node_id FROM execution_attempts WHERE attempt_id=$1 AND kind='profiled_v1'",
    )
    .bind(attempt)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(db)?;
    let Some(node) = node else {
        return Ok(Settlement::NotDue("not_a_profiled_attempt"));
    };
    match settle_pass(state, (attempt, node), None).await? {
        Pass::Done(settlement) => Ok(settlement),
        Pass::ReadBranch { changed } => {
            let branch = read_branch(state, attempt).await?;
            match settle_pass(state, (attempt, node), Some(branch)).await? {
                Pass::Done(Settlement::Unchanged) if changed => Ok(Settlement::Partial),
                Pass::Done(settlement) => Ok(settlement),
                Pass::ReadBranch { .. } => Err(AppError::Internal),
            }
        }
    }
}

/// The bound of the effects pass the Stopped route runs before it answers.
const AT_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// The first settlement pass of a just-recorded stop, run by the Stopped route
/// before it acknowledges the stop. The worker frees its slot only after that
/// acknowledgement, so effects known at the stop (every operation final, or
/// none) are recorded before the slot release. It reads no aq-git: source stays
/// with the sweep. A refusal, a timeout or an operation still in flight leaves
/// the effects to the sweep, which records them once they are known.
pub async fn settle_at_stop(state: &AppState, attempt: Uuid) -> Result<Settlement, AppError> {
    let pass = async {
        let node: Option<Uuid> = sqlx::query_scalar(
            "SELECT node_id FROM execution_attempts WHERE attempt_id=$1 AND kind='profiled_v1'",
        )
        .bind(attempt)
        .fetch_optional(&state.store.pool)
        .await
        .map_err(db)?;
        let Some(node) = node else {
            return Ok(Settlement::NotDue("not_a_profiled_attempt"));
        };
        Ok(match settle_pass(state, (attempt, node), None).await? {
            Pass::Done(settlement) => settlement,
            Pass::ReadBranch { changed: true } => Settlement::Partial,
            Pass::ReadBranch { changed: false } => Settlement::Unchanged,
        })
    };
    tokio::time::timeout(AT_STOP_TIMEOUT, pass)
        .await
        .unwrap_or_else(|_| {
            Err(AppError::UpdatesUnavailable(
                "stopped attempt settlement timed out".into(),
            ))
        })
}

/// One pass under the locks. `branch` is `None` until the task branch was read.
async fn settle_pass(
    state: &AppState,
    (attempt, node): (Uuid, Uuid),
    branch: Option<Option<Branch>>,
) -> Result<Pass, AppError> {
    let done = |settlement: Settlement| -> Result<Pass, AppError> { Ok(Pass::Done(settlement)) };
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
        return done(Settlement::NotDue("stop_not_proven"));
    };
    if !row.get::<bool, _>("holds_task") {
        return done(Settlement::NotDue("claim_released"));
    }
    let reported = match result_locked(&mut tx, attempt).await? {
        Ok(reported) => reported,
        Err(why) => return done(Settlement::NotDue(why)),
    };
    let effects_settled = matches!(hot.effects, Effects::Quiescent { .. });
    let retained = matches!(hot.retention, Retention::Retained { .. });
    if effects_settled && retained {
        tx.commit().await.map_err(db)?;
        return done(Settlement::Unchanged);
    }
    // A reported result proves the harness ran: it is never a refused launch.
    let refused = match &reported {
        Some(_) => None,
        None => launch_refused_locked(&mut tx, attempt).await?,
    };
    // A stopped attempt whose slot is still reported busy (or never reported)
    // has this long after its Stopped receipt to report a result.
    let overdue_at = crate::stall::settings::report_overdue_ms(&mut tx)
        .await
        .map_err(db)?
        .zip(stopped_at)
        .map(|(after, at)| at.saturating_add(after));
    let (trigger, slot) = match refused {
        Some(_) => (Trigger::LaunchRefused, json!(null)),
        None => match slot_freed_locked(&mut tx, attempt, node, &binding, now).await? {
            (true, slot) => (Trigger::SlotFreed, slot),
            // A report received before the stop, or a stop with no readable time,
            // says nothing about this attempt.
            (false, slot)
                if slot["hold_code"].is_string()
                    && slot["report_received_at_ms"]
                        .as_u64()
                        .zip(stopped_at)
                        .is_some_and(|(received, at)| received >= at) =>
            {
                (Trigger::SlotHeld, slot)
            }
            (false, slot) if overdue_at.is_some_and(|at| now >= at) => {
                (Trigger::ReportOverdue, slot)
            }
            // Without a fresh slot report or a readable stop time the attempt
            // was never due; its expired execution deadline makes it due.
            (false, slot) if hot.execution_deadline_ms.is_some_and(|at| now >= at) => {
                (Trigger::DeadlineExpired, slot)
            }
            // Effects are reconciled from the verified stop on, with or
            // without a result, so they never wait for the slot release.
            (false, slot) if reported.is_none() || !effects_settled => {
                (Trigger::StopRecorded, slot)
            }
            (false, _) => {
                tx.commit().await.map_err(db)?;
                return done(Settlement::NotDue("slot_still_held"));
            }
        },
    };
    // A moved branch can be an intermediate agent checkpoint, and even terminal
    // custody confirmation can precede the worker's result report. Preserve the
    // source boundary while exposing the exact recovery step; stop alone must
    // not let replacement steal final work or a still-finishing result.
    let custody_confirmed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_terminal_retention_confirmations WHERE attempt_id=$1)",
    )
    .bind(attempt)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let source_ready = trigger != Trigger::StopRecorded;
    // Commit ledger reconciliation before remote I/O. A slow aq-git read must
    // not roll back effects or leave the attempt without a recorded explanation.
    let needs_branch = !retained && source_ready && branch.is_none();
    let stop = match &hot.stop {
        Stop::Stopped { receipt } => receipt.clone(),
        _ => return Err(AppError::Internal),
    };
    let mut changed = false;
    // The server time of the fact the trigger cites. It is never later than
    // `now`, the row's `recorded_at_ms` when the trigger is first recorded.
    let trigger_at = match trigger {
        Trigger::StopRecorded => stopped_at,
        Trigger::SlotFreed | Trigger::SlotHeld => slot["report_received_at_ms"].as_u64(),
        Trigger::ReportOverdue => overdue_at,
        Trigger::DeadlineExpired => hot.execution_deadline_ms,
        Trigger::LaunchRefused => refused.as_ref().and_then(|r| r["recorded_at_ms"].as_u64()),
    };
    let mut evidence = json!({
        "attempt_id": attempt, "trigger": trigger.name(), "trigger_at_ms": trigger_at,
        "stopped": stop, "stopped_at_ms": stopped_at, "slot": slot, "observed_at_ms": now,
        "terminal_retention_confirmed": custody_confirmed,
    });
    if let Some(reported) = &reported {
        // No worker effects receipt is awaited: the result names no pending
        // effect, and the server reads the ledger and aq-git itself.
        evidence["result"] = json!({"report_id": reported.report_id, "pending_effect_ids": [],
            "changed_nothing": reported.changed_nothing, "pushed": reported.pushed});
    }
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
    } else if !source_ready {
        // A reported result is not owed any more; only its source may be.
        let (disposition, _, fact) =
            source_pending(attempt, custody_confirmed && reported.is_none());
        evidence["source"] = fact;
        Some(disposition)
    } else if needs_branch {
        evidence["source"] = json!({
            "source_disposition": "task_branch_read_pending",
            "blocker": "stopped_source_inspection_pending",
            "owner": "aq_server",
            "next_action": {
                "command": "attempt.show",
                "attempt_id": attempt,
                "request": "AQ retries central source inspection on each sweep. Check aq-git availability if this blocker persists."
            }
        });
        Some("task_branch_read_pending")
    } else {
        let since = unverified_since_locked(&mut tx, attempt).await?;
        let (disposition, receipt, fact) = source_locked(
            &mut tx,
            (&binding, attempt),
            (refused.is_some(), reported.as_ref()),
            branch.flatten(),
            (now, since),
        )
        .await?;
        evidence["source"] = fact;
        if let Some(receipt) = receipt {
            hot.retention = Retention::Retained { receipt };
            changed = true;
        }
        Some(disposition)
    };
    // A run its execution deadline ended without a report settles with the
    // typed outcome `deadline_expired` once its source is final (task 40cab3fa).
    let deadline_ended = reported.is_none()
        && refused.is_none()
        && super::deadline_report::ended_by_deadline(hot.execution_deadline_ms, stopped_at);
    let retained_now = matches!(hot.retention, Retention::Retained { .. });
    if deadline_ended
        && source_ready
        && !needs_branch
        && let (Some(deadline), Some(disposition)) = (hot.execution_deadline_ms, source_disposition)
        && super::deadline_report::source_final(retained_now, Some(disposition))
    {
        // A source retained before this pass keeps the fact of the pass that
        // retained it.
        let fact = match evidence.get("source") {
            Some(fact) => fact.clone(),
            None => sqlx::query_scalar::<_, Value>(
                "SELECT COALESCE(evidence->'source','{}'::jsonb) FROM stopped_attempt_settlements WHERE attempt_id=$1",
            )
            .bind(attempt)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?
            .unwrap_or_else(|| json!({})),
        };
        let disposition = fact["source_disposition"].as_str().unwrap_or(disposition);
        let report = super::deadline_report::record_locked(
            &mut tx,
            (attempt, task),
            (deadline, stopped_at),
            (disposition, &fact),
            now,
        )
        .await?;
        evidence["deadline_expired"] = serde_json::to_value(&report).map_err(internal)?;
    }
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
        needs_branch,
        now,
    )
    .await?;
    tx.commit().await.map_err(db)?;
    if needs_branch {
        return Ok(Pass::ReadBranch { changed });
    }
    let settled = matches!(hot.effects, Effects::Quiescent { .. })
        && matches!(hot.retention, Retention::Retained { .. });
    if changed {
        tracing::warn!(%attempt, %task, trigger = trigger.name(), effects = ?effects_disposition,
            source = ?source_disposition, result = reported.is_some(),
            "stopped attempt settled by the server");
    }
    done(match (changed, settled) {
        (true, true) => Settlement::Settled,
        (true, false) => Settlement::Partial,
        (false, _) => Settlement::Unchanged,
    })
}

/// The current result of a stopped attempt, when it reported one that this
/// owner may settle.
struct Reported {
    report_id: Uuid,
    /// The result says it changed nothing ([`aq_delivery::git_grant::changed_nothing`]).
    changed_nothing: bool,
    /// The task branch head the result named and aq-git confirmed.
    pushed: Option<aq_delivery::git_grant::PushedRef>,
}

/// `Ok(None)`: no result. `Ok(Some)`: a current result naming no pending
/// effect that no other owner is settling. `Err`: why this owner leaves the
/// attempt to another owner.
async fn result_locked(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
) -> Result<Result<Option<Reported>, &'static str>, AppError> {
    let row = sqlx::query(
        "SELECT EXISTS(SELECT 1 FROM profiled_stopped_dispositions WHERE attempt_id=$1) AS disposed,
                EXISTS(SELECT 1 FROM profiled_result_reports WHERE attempt_id=$1) AS reported,
                EXISTS(SELECT 1 FROM profiled_task_completions WHERE attempt_id=$1) AS completion,
                h.report_id, r.report_bytes,
                (SELECT s.disposition FROM profiled_auto_settlements s
                  WHERE s.report_id=h.report_id AND s.attempt_id=$1) AS settlement
         FROM (SELECT $1::uuid AS attempt_id) x
         LEFT JOIN profiled_result_heads h USING(attempt_id)
         LEFT JOIN profiled_result_reports r ON r.report_id=h.report_id AND r.attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if row.get::<bool, _>("disposed") {
        return Ok(Err("owner_disposition_recorded"));
    }
    let (report_id, bytes): (Option<Uuid>, Option<Vec<u8>>) =
        (row.get("report_id"), row.get("report_bytes"));
    let (report_id, bytes) = match (report_id, bytes) {
        (Some(id), Some(bytes)) => (id, bytes),
        _ if row.get::<bool, _>("reported") => return Ok(Err("result_head_unknown")),
        _ => return Ok(Ok(None)),
    };
    if row.get::<bool, _>("completion") {
        return Ok(Err("task_completion_recorded"));
    }
    match row.get::<Option<String>, _>("settlement").as_deref() {
        // Delivery's merge settles a confirmed result's facts (`record_delivered_facts`).
        Some("confirmed") => return Ok(Err("result_delivered")),
        Some("prepared" | "possible") => return Ok(Err("completion_in_flight")),
        _ => {}
    }
    let report = aq_admission::result_record::decode_report(&bytes).map_err(internal)?;
    if report.binding.attempt_id != attempt || report.report_id != report_id {
        return Err(AppError::Internal);
    }
    if !report.pending_effect_ids.is_empty() {
        // The worker named effects of its own; their owner settles them.
        return Ok(Err("result_effects_pending"));
    }
    let pushed = aq_delivery::git_grant::pushed_of(&mut **tx, report_id)
        .await
        .map_err(db)?;
    Ok(Ok(Some(Reported {
        report_id,
        changed_nothing: aq_delivery::git_grant::changed_nothing(&report),
        pushed,
    })))
}

/// Delivery's own record that the attempt's result head is published: merged
/// into main (merge evidence or an ancestry receipt for the result, or a merge
/// of exactly one of `heads`), or the head of the task's open pull request.
async fn published_locked(
    tx: &mut Transaction<'_, Postgres>,
    (attempt, task): (Uuid, Uuid),
    report: Option<Uuid>,
    heads: &[String],
) -> Result<Option<(&'static str, Value)>, AppError> {
    let merged: Option<Value> = sqlx::query_scalar(
        "SELECT COALESCE(
           (SELECT jsonb_build_object('evidence','merge','operation_id',m.operation_id,
                   'pull_request',m.pull_request,'target_ref',m.target_ref,
                   'expected_head_sha',m.expected_head_sha,'merge_sha',m.merge_sha,
                   'result_id',m.result_id)
              FROM delivery_merge_evidence m
             WHERE m.task_id=$1 AND ((m.result_id=$2 AND m.attempt_id=$3)
                                     OR m.expected_head_sha=ANY($4))
             ORDER BY m.observed_at_ms DESC,m.operation_id LIMIT 1),
           (SELECT jsonb_build_object('evidence','ancestry','operation_id',d.operation_id,
                   'original_head',d.original_head,'published_head',d.published_head)
              FROM delivery_ancestry_receipts d
             WHERE d.report_id=$2 AND d.attempt_id=$3 AND d.task_id=$1),
           (SELECT jsonb_build_object('evidence','pull_request','pull_request',p.number,
                   'url',p.url,'head',p.checks_head)
              FROM delivery_pull_requests p
             WHERE p.task_id=$1 AND p.state='merged' AND p.checks_head=ANY($4)))",
    )
    .bind(task)
    .bind(report)
    .bind(attempt)
    .bind(heads)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if let Some(merged) = merged {
        return Ok(Some(("merged_to_main", merged)));
    }
    let open: Option<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('evidence','pull_request','pull_request',p.number,
                'url',p.url,'head',p.checks_head)
           FROM delivery_pull_requests p
          WHERE p.task_id=$1 AND p.state='open' AND p.checks_head=ANY($2)",
    )
    .bind(task)
    .bind(heads)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    Ok(open.map(|open| ("open_pull_request", open)))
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
    // The worker's native Stopped receipt, or a lost-attempt release: the
    // server's own proof of a rebooted node's stop (`reboot_stop`) included.
    let row: Option<(String, Option<i64>)> = sqlx::query_as(
        "SELECT encode(sha256(receipt_bytes),'hex'),
                (convert_from(receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint
         FROM profiled_stopped_receipts WHERE attempt_id=$1
         UNION ALL
         SELECT receipt_digest,(extract(epoch FROM recorded_at)*1000)::bigint
         FROM lost_attempt_releases WHERE attempt_id=$1
           AND $2='aq.lost-attempt-release/'||$1::text",
    )
    .bind(attempt)
    .bind(receipt.id.as_str())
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
/// boot other than the attempt's (the worker process that ran it is gone). For a
/// slot still listed, the evidence's `hold_code` is its code when that is a hold.
async fn slot_freed_locked(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    node: Uuid,
    binding: &LaunchBinding,
    now: u64,
) -> Result<(bool, Value), AppError> {
    use aq_dashboard_contract::HeldSlotIdentity;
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
    let listed = report.zip(slot).and_then(|(r, slot)| {
        (r.unavailable.iter()).find(|u| i64::from(u.slot) == i64::from(slot))
    });
    let (freed, reason) = match (slot, report) {
        (_, None) => (false, "fresh_slot_report_missing"),
        (_, Some(r)) if r.boot_id != boot_id => (true, "worker_boot_changed"),
        (None, Some(_)) => (false, "slot_unassigned"),
        (Some(_), Some(_)) if listed.is_some() => (false, "slot_reported_held"),
        (Some(_), Some(_)) => (true, "slot_reported_free"),
    };
    let another = |identity: &Option<HeldSlotIdentity>| matches!(identity, Some(HeldSlotIdentity::Known { attempt_id, .. }) if *attempt_id != attempt);
    let hold_code = listed
        .filter(|u| !WORKER_BUSY_CODES.contains(&u.code.as_str()) && !another(&u.identity))
        .map(|u| &u.code);
    // `observed_at_ms` is the worker's clock; `report_received_at_ms` is the
    // server's and is what a `slot_freed` trigger cites.
    let received = report
        .and(observation.age_ms)
        .map(|age| now.saturating_sub(age));
    Ok((
        freed,
        json!({"slot": slot, "report_state": observation.state, "report_age_ms": observation.age_ms,
            "report_observed_at_ms": report.map(|r| r.observed_at_ms),
            "report_received_at_ms": received, "reason": reason, "hold_code": hold_code}),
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
        fact["blocker"] = json!("stopped_operations_in_flight");
        fact["next_action"] = json!({"command": "operation.show",
            "request": "Inspect in_flight_operations at their dispatch owner; AQ retries reconciliation after they finish. Do not issue replacement operations."});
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

/// Since when the attempt's task branch has been unverified (unread or missing
/// in aq-git, or already `source_not_found`), when its recorded source is one
/// of those. A row from before this field counts from its last update.
async fn unverified_since_locked(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
) -> Result<Option<u64>, AppError> {
    let since: Option<i64> = sqlx::query_scalar(
        "SELECT COALESCE((evidence#>>'{source,unverified_since_ms}')::bigint, updated_at_ms)
         FROM stopped_attempt_settlements WHERE attempt_id=$1 AND source_disposition=ANY($2)",
    )
    .bind(attempt)
    .bind(&UNVERIFIED[..])
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    Ok(since.and_then(|at| u64::try_from(at).ok()))
}

/// Whether the stopped-attempt settlement recorded `source_not_found` for the
/// attempt: aq-git did not show its task branch within [`SOURCE_VERIFY_LIMIT_MS`].
pub(crate) async fn source_not_found(state: &AppState, attempt: Uuid) -> Result<bool, AppError> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM stopped_attempt_settlements
          WHERE attempt_id=$1 AND source_disposition='source_not_found')",
    )
    .bind(attempt)
    .fetch_one(&state.store.pool)
    .await
    .map_err(db)
}

/// The source the attempt left: (`source_disposition`, receipt when retained, evidence).
async fn source_locked(
    tx: &mut Transaction<'_, Postgres>,
    (binding, attempt): (&LaunchBinding, Uuid),
    (launch_refused, reported): (bool, Option<&Reported>),
    branch: Option<Branch>,
    (now, unverified_since): (u64, Option<u64>),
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
    let (project, task) = (spec.lifecycle.project_id, spec.task.task_id);
    // The task branch head the result named, which aq-git confirmed when the
    // result was recorded.
    if let Some(reported) = reported
        && let Some(pushed) = &reported.pushed
    {
        end_push_owed(tx, (project, task), now).await?;
        let fact = json!({"ref": pushed.reference, "head": pushed.head});
        let receipt = reference(format!("aq.git-task-ref/{}", reported.report_id), &fact)?;
        let mut shown = fact;
        shown["source_disposition"] = json!("result_pushed");
        return Ok(("result_pushed", Some(receipt), shown));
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
        let at = (now, unverified_since);
        return branch_locked(tx, (attempt, project, task), reported, branch, at).await;
    }
    // The attempt's own verified input export, as for a launch that never
    // started. A result that changed something is not in that export.
    if reported.is_some_and(|r| !r.changed_nothing) {
        return Ok((
            "source_unavailable",
            None,
            json!({"source_disposition": "source_unavailable", "reason": "result_source_not_retained",
                "owner": "aq_server",
                "detail": "The result reported changes, and no retained checkpoint or Git task branch holds them."}),
        ));
    }
    let mut read = sqlx::Connection::begin(&mut **tx).await.map_err(db)?;
    let export = source_receipt_locked(&mut read, attempt).await;
    let reason = if launch_refused {
        "launch_refused_before_harness"
    } else if reported.is_some() {
        "result_changed_nothing"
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

/// Source custody from the attempt's task branch in aq-git, or from
/// delivery's record that its head is merged into main or is the head of an
/// open pull request.
async fn branch_locked(
    tx: &mut Transaction<'_, Postgres>,
    (attempt, project, task): (Uuid, Uuid, Uuid),
    reported: Option<&Reported>,
    branch: Branch,
    (now, unverified_since): (u64, Option<u64>),
) -> Result<(&'static str, Option<ArtifactRef>, Value), AppError> {
    let id = format!("aq.git-task-ref/{attempt}");
    let since = unverified_since.unwrap_or(now).min(now);
    let head = match branch.head {
        Ok(head) => head,
        Err(reason) => {
            let fact = json!({"source_disposition": "task_branch_unread", "reason": reason,
                "ref": branch.task_ref, "owner": "aq_server", "unverified_since_ms": since});
            return Ok(unverified("task_branch_unread", fact, (now, since)));
        }
    };
    let retained = |disposition: &'static str, fact: Value| -> Result<_, AppError> {
        let receipt = reference(id.clone(), &fact)?;
        let mut shown = fact;
        shown["source_disposition"] = json!(disposition);
        Ok((disposition, Some(receipt), shown))
    };
    if head.is_some() && head != branch.lease {
        if reported.is_some() {
            end_push_owed(tx, (project, task), now).await?;
        }
        return retained(
            "task_branch_pushed",
            json!({"ref": branch.task_ref, "head": head}),
        );
    }
    let heads: Vec<String> = head.iter().cloned().collect();
    let report = reported.map(|r| r.report_id);
    if let Some((disposition, published)) =
        published_locked(tx, (attempt, task), report, &heads).await?
    {
        if reported.is_some() {
            end_push_owed(tx, (project, task), now).await?;
        }
        return retained(
            disposition,
            json!({"ref": branch.task_ref, "head": head, "lease": branch.lease,
                "published": published}),
        );
    }
    if head.is_none() && branch.lease.is_some() {
        // The branch held a pushed head once and is gone, and no merge or open
        // pull request holds it. The server reads aq-git again on each pass.
        let fact = json!({"source_disposition": "task_branch_missing", "ref": branch.task_ref,
            "lease": branch.lease, "owner": "aq_server", "unverified_since_ms": since,
            "detail": "The task branch is missing in aq-git, and no merge into main or open pull request records its head. AQ reads aq-git again on each pass."});
        return Ok(unverified("task_branch_missing", fact, (now, since)));
    }
    if reported.is_some_and(|r| r.changed_nothing) {
        return retained(
            "result_unchanged",
            json!({"ref": branch.task_ref, "head": head, "changed": false}),
        );
    }
    // No checkpoint reached the branch before the slot was freed: the work
    // since the lease is not retained, and a successor resumes from the branch
    // where the lease left it. A result's owed push is given up too: its
    // worker has stopped and will not push.
    if reported.is_some() {
        end_push_owed(tx, (project, task), now).await?;
    }
    retained(
        "unpushed_work_not_retained",
        json!({"ref": branch.task_ref, "head": head, "owed_push_given_up": true,
            "reason": "no_checkpoint_before_slot_free"}),
    )
}

/// An unverified task branch (`task_branch_unread` or `task_branch_missing`)
/// until [`SOURCE_VERIFY_LIMIT_MS`] after `since`, then the typed outcome
/// `source_not_found`. Neither retains anything: retention stays pending, and a
/// branch aq-git shows on a later pass is still retained.
fn unverified(
    disposition: &'static str,
    fact: Value,
    (now, since): (u64, u64),
) -> (&'static str, Option<ArtifactRef>, Value) {
    if now.saturating_sub(since) < SOURCE_VERIFY_LIMIT_MS {
        return (disposition, None, fact);
    }
    let found = json!({
        "source_disposition": "source_not_found",
        "reason": disposition,
        "ref": fact["ref"], "lease": fact["lease"], "read_failure": fact["reason"],
        "unverified_since_ms": since, "limit_ms": SOURCE_VERIFY_LIMIT_MS,
        "owner": "project_supervisor",
        "next_action": {
            "command": "attempt.show",
            "request": "AQ did not find the attempt's task branch in aq-git within the verification bound. A result whose pushed head aq-git cannot confirm is refused finally, so its worker frees the slot. Inspect the attempt and decide the lineage: restore the branch in aq-git (AQ still reads it on each pass), or use task.retry with fresh=true or attempt.abandon."
        },
        "detail": "No retained source was found: retention stays pending and nothing is invented."
    });
    ("source_not_found", None, found)
}

/// A verified stop ends execution authority, but the worker may still be copying
/// or pushing its work. Never turn its input/lease into proof that work was lost.
fn source_pending(
    attempt: Uuid,
    custody_confirmed: bool,
) -> (&'static str, Option<ArtifactRef>, Value) {
    let (disposition, blocker, detail) = if custody_confirmed {
        (
            "worker_report_pending",
            "stopped_report_recovery_required",
            "Terminal custody is confirmed, but the worker may still owe a result. Its finishing slot and original report journal remain protected.",
        )
    } else {
        (
            "worker_source_pending",
            "stopped_source_recovery_required",
            "The worker may still be retaining final work. AQ reconciles effects now and preserves local work until the worker finishes or the existing deadline/report grace boundary is reached.",
        )
    };
    (
        disposition,
        None,
        json!({
            "source_disposition": disposition,
            "blocker": blocker,
            "owner": "aq_operator",
            "next_action": {
                "command": "aq-worker reconcile-native",
                "attempt_id": attempt,
                "request": "On the assigned worker, run aq-worker --config <worker.toml> reconcile-native --native-config <native.json> --attempt-id <attempt_id>. Resolve any reported retention quota or service refusal and replay the same command."
            },
            "detail": detail
        }),
    )
}

/// Ends a `source_push_owed` hold of the task: the server settled the stopped
/// attempt's source, so no push from the worker is awaited any more.
async fn end_push_owed(
    tx: &mut Transaction<'_, Postgres>,
    at: (Uuid, Uuid),
    now: u64,
) -> Result<(), AppError> {
    let now = i64::try_from(now)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .ok_or(AppError::Internal)?;
    aq_machine_control::holds::push_settled(tx, at, now)
        .await
        .map_err(crate::machine_api::mapped)?;
    Ok(())
}

/// Upserts the attempt's row when its trigger or a disposition changed.
///
/// `recorded_at_ms` is when the row's current trigger was recorded: a new
/// trigger rewrites it, and while the trigger is unchanged the evidence it
/// cites (`slot`, `trigger_at_ms`) is kept from that pass. So the row is never
/// older than its trigger evidence, even when a pass before the slot release
/// first created it as `stop_recorded`. A row written before `trigger_at_ms`
/// existed is rewritten like a new trigger.
async fn record_locked(
    tx: &mut Transaction<'_, Postgres>,
    (attempt, task): (Uuid, Uuid),
    trigger: Trigger,
    (effects, source): (Option<&'static str>, Option<&'static str>),
    evidence: &Value,
    inspecting_source: bool,
    now: u64,
) -> Result<(), AppError> {
    let now = i64::try_from(now).map_err(internal)?;
    sqlx::query(
        "INSERT INTO stopped_attempt_settlements(attempt_id,task_id,trigger,effects_disposition,
            source_disposition,evidence,recorded_at_ms,updated_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$7)
         ON CONFLICT(attempt_id) DO UPDATE SET trigger=EXCLUDED.trigger,
            effects_disposition=EXCLUDED.effects_disposition,
            source_disposition=EXCLUDED.source_disposition,
            evidence=stopped_attempt_settlements.evidence || CASE
              WHEN stopped_attempt_settlements.trigger=EXCLUDED.trigger
                AND stopped_attempt_settlements.evidence->'trigger_at_ms' IS NOT NULL
              THEN EXCLUDED.evidence - 'slot' - 'trigger_at_ms' ELSE EXCLUDED.evidence END,
            recorded_at_ms=CASE WHEN stopped_attempt_settlements.trigger=EXCLUDED.trigger
                AND stopped_attempt_settlements.evidence->'trigger_at_ms' IS NOT NULL
              THEN stopped_attempt_settlements.recorded_at_ms ELSE EXCLUDED.recorded_at_ms END,
            updated_at_ms=GREATEST(stopped_attempt_settlements.recorded_at_ms,EXCLUDED.recorded_at_ms,
              EXCLUDED.updated_at_ms)
         WHERE (NOT $8 OR stopped_attempt_settlements.effects_disposition
                   IS DISTINCT FROM EXCLUDED.effects_disposition
                   OR stopped_attempt_settlements.source_disposition IN ('worker_source_pending','worker_report_pending'))
           AND (stopped_attempt_settlements.trigger,stopped_attempt_settlements.effects_disposition,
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
    .bind(inspecting_source)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// The claiming attempt of a task as `task.retry` reads it when that attempt's node has no
/// fresh slot report (the node or its worker is offline): no worker will report or settle it,
/// so only server-owned stop, effects, source and publication facts decide what a retry does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OfflineHolder {
    pub attempt: Uuid,
    pub node: Uuid,
    /// The node's slot report state (never fresh).
    pub report_state: aq_machine_control::slot_availability::SlotAvailabilityState,
    /// The attempt's state names a Stopped (or NotStarted) receipt, the stop proof B4's
    /// replacement owner requires.
    pub stop_proven: bool,
    pub effects_quiescent: bool,
    pub source_retained: bool,
    /// Delivery's current result is merged, on an open pull request, or has a running
    /// publication or a merge that did not fail.
    pub live_publication: bool,
}
impl OfflineHolder {
    /// Stop, effects and source are proven and nothing is published: the retained result and
    /// source are what a successor reuses, so the claim can be released for replacement.
    pub fn releasable(&self) -> bool {
        self.stop_proven && self.effects_quiescent && self.source_retained && !self.live_publication
    }
}

/// The profiled attempt holding `task` when its node is offline, else `None`: its slot report
/// is stale or from another boot, or it never reported slots and its heartbeat is offline.
pub(crate) async fn offline_holder(
    state: &AppState,
    task: Uuid,
) -> Result<Option<OfflineHolder>, AppError> {
    use aq_machine_control::slot_availability::{SlotAvailabilityState, latest};
    let now = now_ms(state)?;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let row = sqlx::query(
        "SELECT a.attempt_id,a.node_id,h.state FROM execution_attempts a
         JOIN profiled_authority_hot h USING(attempt_id)
         WHERE a.task_id=$1 AND a.holds_task AND a.kind='profiled_v1'
         ORDER BY a.attempt_id LIMIT 1",
    )
    .bind(task)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let (attempt, node): (Uuid, Uuid) = (row.get("attempt_id"), row.get("node_id"));
    let observation = latest(&mut tx, node, now)
        .await
        .map_err(crate::machine_api::mapped)?;
    // A node that never reported its slots may be an online worker that does not report
    // them; it is offline only once its heartbeat is too (`admin_api::worker_status`).
    let offline_after = i64::try_from(state.config.workers.offline_after_secs.saturating_mul(1000))
        .map_err(internal)?;
    let heartbeat_offline: bool = sqlx::query_scalar(
        "SELECT revoked_at IS NOT NULL OR last_seen_at IS NULL
           OR last_seen_at < to_timestamp(($2::bigint-$3::bigint)/1000.0)
         FROM nodes WHERE id=$1",
    )
    .bind(node)
    .bind(i64::try_from(now).map_err(internal)?)
    .bind(offline_after)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .unwrap_or(true);
    let offline = match observation.state {
        SlotAvailabilityState::Fresh => false,
        SlotAvailabilityState::Unreported => heartbeat_offline,
        SlotAvailabilityState::Stale | SlotAvailabilityState::SupersededBoot => true,
    };
    if !offline {
        return Ok(None);
    }
    let hot: HotState = serde_json::from_value(row.get("state")).map_err(internal)?;
    // The stop receipt B4's replacement owner releases on (it verifies it again under its locks).
    let stop_proven = matches!(hot.stop, Stop::Stopped { .. } | Stop::NotStarted { .. });
    let live_publication: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_result_heads h WHERE h.attempt_id=$2 AND (
             EXISTS(SELECT 1 FROM playbook_host_operations o WHERE o.subject_id=$1::text
               AND o.request#>>'{result_ready,result_id}'=h.report_id::text
               AND (o.status='running' OR (o.command_name='pull_request.merge'
                 AND o.status NOT IN ('conflict','refused','not_mergeable','failed'))))
          OR EXISTS(SELECT 1 FROM delivery_merge_evidence m WHERE m.task_id=$1
               AND m.result_id=h.report_id AND m.attempt_id=$2)
          OR EXISTS(SELECT 1 FROM delivery_ancestry_receipts d WHERE d.task_id=$1
               AND d.report_id=h.report_id AND d.attempt_id=$2)))
         OR EXISTS(SELECT 1 FROM delivery_pull_requests p WHERE p.task_id=$1 AND p.state='open')",
    )
    .bind(task)
    .bind(attempt)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(Some(OfflineHolder {
        attempt,
        node,
        report_state: observation.state,
        stop_proven,
        effects_quiescent: matches!(hot.effects, Effects::Quiescent { .. }),
        source_retained: matches!(hot.retention, Retention::Retained { .. }),
        live_publication,
    }))
}
