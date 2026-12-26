//! Host catalog 2.3.0 (Epic 0, spec 0016 section 6.2), the decision commands
//! `work.complete`, `work.return`, `work.hold` and `supervisor.notify`: which
//! task and result a command names, what it answers, and the rows it writes
//! (`delivery_decisions`, `delivery_tasks.returns`,
//! `delivery_notifications`). The server's intent rows, settlement and
//! supervisor message are in aq-server.
//!
//! Decisions are per result. `completed`, `returned` and `evidence_only` are final. A `held`
//! result can rejoin delivery when the host verifies its publication lease.
//! `returns` counts each charged result sent back once.
use crate::{
    Error, Result,
    delivery_store::{DeliveryPort, Latest, locate},
    digest,
    host_values::{HostResult, text},
    host10::ResultReady,
};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use std::{sync::Mutex, time::Duration};
use uuid::Uuid;

mod deliverable;
mod recorded_merge;
pub use aq_delivery::result_guard::{ACTORLESS_LINEAGE, OWNER_DRAFT, PR_IN_MERGE_QUEUE};
pub use deliverable::*;
pub use recorded_merge::*;

/// What the server's settlement did to a result for `work.complete` or
/// `work.return`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Settled {
    /// A validated Graph receipt completed the task and released the claim.
    Completed,
    /// Publication is settled; retained evidence does not complete the task.
    EvidenceOnly,
    /// The result is refused for rework: the task goes to a new attempt.
    Returned,
    /// Nothing changed: the attempt moved past the result (it is not the
    /// current report head, the attempt no longer holds the task, its stop is
    /// not proven, it was revoked or cancelled), or the result was settled
    /// the other way.
    Stale,
    /// Dispatched with no Graph answer yet: a replay sends the same payload.
    Pending,
    /// Refused by the guard ([`deliverable()`]): the result's process outcome
    /// is not success, or it has no source receipt. Nothing was completed,
    /// the attempt keeps the task, and the result is held with
    /// [`NOT_DELIVERABLE`].
    NotDeliverable,
}

/// The server's settlement, as `work.complete` and `work.return` call it. A
/// port, so that the commands can be tested without a recorded result.
#[async_trait::async_trait]
pub trait DeliverySettlement: Send + Sync {
    /// Completes the task with `result`.
    async fn complete(&self, result: Uuid) -> Result<Settled>;
    /// Refuses `result` for rework with the playbook's `reason` code.
    async fn send_back(&self, result: Uuid, reason: &str) -> Result<Settled>;
    /// Report a verified merge that normal settlement cannot complete, once per result.
    async fn unsettled_merge(&self, _task: Uuid, _result: Uuid, _now_ms: i64) -> Result<()> {
        Ok(())
    }
    /// End interrupted results whose source custody could not be established in time.
    async fn release_unavailable_source(&self, _owner: Uuid) -> Result<Vec<Uuid>> {
        Ok(Vec::new())
    }
    /// Results whose original claims and custody are held by fix-forward.
    async fn repair_holds(&self) -> Result<Vec<Uuid>> {
        Ok(Vec::new())
    }
    /// Open a fresh pull request for results held `pull_request_closed`
    /// whose task branch was republished after its only pull request closed
    /// unmerged; returns the results whose hold that cleared.
    async fn reopen_closed_pull_requests(&self, _now_ms: i64) -> Result<Vec<Uuid>> {
        Ok(Vec::new())
    }
}

/// Rotate through admitted decisions, including final receipts for which the
/// engine may have lost the answer. Only the engine owner drives a replay.
#[derive(Default)]
pub struct Recovery(Mutex<RecoveryCursor>);

#[derive(Clone, Default)]
struct RecoveryCursor {
    ledger: String,
    engine: Option<String>,
    /// Where the engine's recovery queue continues (its dispatched and
    /// unknown operations, task 5d1e2f30).
    queue: Option<String>,
}

impl Recovery {
    pub async fn tick(
        &self,
        pool: &PgPool,
        namespace: &crate::Namespace,
        owner: &aq_playbook_host::Owner,
        deadline: Duration,
        (now_ms, route_error_retries): (i64, u32),
    ) -> Result<()> {
        let cursor = self.0.lock().map_err(|_| Error::Unknown)?.clone();
        let intents = recovery_batch(pool, namespace, &cursor.ledger).await?;
        let ledger = intents.last().cloned().unwrap_or_default();
        let page = owner
            .call(
                aq_playbook_host::Request::ReconcileDelivery {
                    intents,
                    scan_after: cursor.engine,
                    queue_after: cursor.queue,
                    now_ms,
                },
                deadline,
            )
            .await?;
        let engine = serde_json::from_value(page["next_after"].clone())?;
        let queue = serde_json::from_value(page["queue_next"].clone())?;
        *self.0.lock().map_err(|_| Error::Unknown)? = RecoveryCursor {
            ledger,
            engine,
            queue,
        };
        // A routing run retired for a command that was never started leaves
        // its task unrouted: ask about the task again (bounded per version).
        let retired: Vec<Uuid> = (page["retired_tasks"].as_array().into_iter().flatten())
            .filter_map(|task| task.as_str()?.parse().ok())
            .collect();
        if !retired.is_empty() {
            let mut tx = crate::bridge_tx(pool).await?;
            let again = crate::route_store::retry_after_error(
                &mut tx,
                &retired,
                route_error_retries,
                now_ms,
            );
            let again = again.await?;
            tx.commit().await?;
            tracing::info!(
                retired = retired.len(),
                asked_again = again,
                "routing runs retired for an unstarted command"
            );
        }
        Ok(())
    }
}

async fn recovery_batch(
    pool: &PgPool,
    namespace: &crate::Namespace,
    after: &str,
) -> Result<Vec<String>> {
    let mut tx = crate::bridge_tx(pool).await?;
    let ids = sqlx::query_scalar(
        "SELECT intent_id FROM playbook_effects WHERE namespace_id=$1 AND generation=$2 \
         AND intent_id>$3 AND command_name=ANY($4) \
         AND NOT playbook_run_finished($1,$2,run_id) ORDER BY intent_id LIMIT 4",
    )
    .bind(namespace.namespace_id)
    .bind(namespace.generation)
    .bind(after)
    .bind(aq_playbook_host::DELIVERY_RECOVERY_COMMANDS.as_slice())
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(ids)
}

/// Settle an admitted decision, then project its answer into delivery. The
/// native settlement and the projection both replay by result identity.
pub async fn settle(
    port: &dyn DeliverySettlement,
    pool: &PgPool,
    now: impl FnOnce() -> Result<i64>,
    command: &str,
    input: &Value,
    (task, result): (Uuid, Uuid),
) -> Result<HostResult> {
    let reason = input["reason"].as_str();
    let resolution = match command {
        "work.complete"
            if crate::delivery_store::external_replays::announced_checks_recovery(
                pool, task, result,
            )
            .await? =>
        {
            let decision = settle_recorded_merge(port, pool, now()?, (task, result)).await?;
            return match decision.as_deref() {
                Some("completed") => Ok(answer("completed")),
                Some("returned" | "evidence_only") => Ok(refused("stale_result")),
                _ => Err(Error::Unknown),
            };
        }
        "work.complete" => port.complete(result).await?,
        // A paused task gets no result back until task.resume, which has the
        // held result announced again. No catalog has a reason for a pause.
        "work.return" if aq_machine_control::holds::paused(pool, task).await => {
            tracing::info!(%task, %result, "work.return refused: the task is paused");
            return Ok(refused("stale_result"));
        }
        "work.return" => {
            port.send_back(result, reason.ok_or(Error::Invalid)?)
                .await?
        }
        _ => return Err(Error::Invalid),
    };
    let (answer, decision) = settled(command, resolution).ok_or(Error::Unknown)?;
    if let Some(decision) = decision {
        let mut tx = crate::bridge_tx(pool).await?;
        // The native settlement owns the fallback reason; replay projects the
        // same durable detail even if the current harness pins change again.
        let fallback: Option<String> = if decision == "returned" {
            sqlx::query_scalar("SELECT evidence->>'detail' FROM profiled_auto_settlements WHERE report_id=$1 AND reason=$2")
                .bind(result).bind("return_harness_ineligible")
                .fetch_optional(&mut *tx).await?.flatten()
        } else {
            None
        };
        let d = Decision {
            task,
            result,
            decision,
            reason: if fallback.is_some() {
                Some("return_harness_ineligible")
            } else {
                reason
            },
            detail: fallback.as_deref().or_else(|| input["detail"].as_str()),
            update_from_main: input["update_from_main"].as_bool(),
        };
        let at = now()?;
        let recorded = record(&mut tx, &d, at).await?;
        if recorded && decision == "returned" {
            // An admitted explicit work.return releases delivery's gate. Ordinary
            // claim release never authorizes this transition.
            sqlx::query("UPDATE task_holds SET cleared_at=to_timestamp($2::bigint/1000.0),cleared_by='claim_released' WHERE task_id=$1 AND cleared_at IS NULL AND reason IN ('delivery_policy_held','returns_exhausted','delivery_result_held') AND attempt_id IN (SELECT attempt_id FROM profiled_result_reports WHERE report_id=$3)")
                .bind(task).bind(at).bind(result).execute(&mut *tx).await?;
        }
        tx.commit().await?;
    }
    Ok(answer)
}

/// The task and result a decision command names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Named {
    /// The task's latest result.
    Latest { task: Uuid, latest: Latest },
    /// A task of a served project that has no result: `unknown_result` if
    /// the task exists, `unknown_task` otherwise (the caller reads the
    /// Graph, in the namespace's workspace).
    Resultless(Uuid),
    /// The catalog's refusal reason: `unknown_task` (no such task, or one
    /// of a project this namespace does not deliver for), `unknown_result`
    /// or `stale_result` (a result of the task, but not its latest).
    Refused(&'static str),
}

/// What `input` (`task`, `result_id`) names. `own` is the namespace's
/// workspace and project; as for `aq.work.result_ready`, the project served
/// is the namespace's, or every bound project with `installation_routing`.
pub async fn named(
    port: &dyn DeliveryPort,
    input: &Value,
    own: (Uuid, Uuid),
    installation_routing: bool,
) -> Result<Named> {
    let Ok(task) = Uuid::parse_str(text(input, "task")?) else {
        return Ok(Named::Refused("unknown_task"));
    };
    let (latest, at, bound) = locate(port, task, own).await?;
    if !bound || (at.1 != own.1 && !(installation_routing || cfg!(feature = "scoped_playbooks"))) {
        return Ok(Named::Refused("unknown_task"));
    }
    let Some(latest) = latest else {
        return Ok(Named::Resultless(task));
    };
    let Ok(result) = Uuid::parse_str(text(input, "result_id")?) else {
        return Ok(Named::Refused("unknown_result"));
    };
    if latest.result_id == result {
        return Ok(Named::Latest { task, latest });
    }
    Ok(Named::Refused(
        match port.has_result(task, result).await? {
            true => "stale_result",
            false => "unknown_result",
        },
    ))
}

fn answer(outcome: &str) -> HostResult {
    HostResult {
        outcome: outcome.into(),
        output: json!({}),
    }
}
pub fn refused(reason: &str) -> HostResult {
    HostResult {
        outcome: "refused".into(),
        output: json!({"reason": reason}),
    }
}

/// The answer of `work.complete` (`completed`) or `work.return`
/// (`returned`) on a result whose `decision` is already recorded: its own
/// outcome again (a later run's call settles nothing more, and `returns` is
/// not counted again), `stale_result` for the other final decision, and
/// `None` when the settlement is still to run (no decision, or a hold).
pub fn already(command: &str, decision: Option<&str>) -> Option<HostResult> {
    let own = outcome_of(command);
    match decision {
        Some(d @ ("completed" | "returned")) if d == own => Some(answer(own)),
        Some("completed" | "returned" | "evidence_only") => Some(refused("stale_result")),
        _ => None,
    }
}

/// The answer to `work.complete` or `work.return` once the settlement ran,
/// with the decision to record; `None` while the settlement is pending.
pub fn settled(command: &str, settled: Settled) -> Option<(HostResult, Option<&'static str>)> {
    let own = outcome_of(command);
    match settled {
        Settled::Completed | Settled::Returned if decision_of(settled) == own => {
            Some((answer(own), Some(own)))
        }
        Settled::Stale | Settled::EvidenceOnly => Some((refused("stale_result"), None)),
        // Catalog 2.3.0 has no evidence-only success outcome. Publication is
        // durably settled already; refuse completion using its existing reason.
        // The catalog's refusal reasons are fixed; the hold the settlement
        // recorded names the cause (`delivery_decisions.reason`).
        Settled::NotDeliverable => Some((refused("stale_result"), None)),
        _ => None,
    }
}
fn outcome_of(command: &str) -> &'static str {
    match command {
        "work.complete" => "completed",
        _ => "returned",
    }
}
fn decision_of(settled: Settled) -> &'static str {
    match settled {
        Settled::Completed => "completed",
        _ => "returned",
    }
}
/// The `held` answer of `work.hold`.
pub fn held() -> HostResult {
    answer("held")
}
/// The `sent` or `duplicate` answer of `supervisor.notify`.
pub fn notified(duplicate: bool) -> HostResult {
    answer(if duplicate { "duplicate" } else { "sent" })
}

/// The decision recorded on `result`, if any.
pub async fn decision(db: &mut PgConnection, result: Uuid) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT decision FROM delivery_decisions WHERE result_id=$1")
            .bind(result)
            .fetch_optional(db)
            .await?,
    )
}

/// The terminal Graph conflict `result`'s settlement is held on, if any
/// (`graph_version_conflict`, `graph_completion_receipt_conflict`). Graph
/// refused the task's completion at the version AQ admitted, so the result
/// is not the task's accepted work. Only its owner can release that hold
/// (task 5b1f3e0e): until then no merge may land the result on the target.
pub async fn settlement_conflict(
    db: &mut PgConnection,
    result: Uuid,
) -> Result<Option<&'static str>> {
    use aq_profiled_state::graph_completion::{RECEIPT_CONFLICT, VERSION_CONFLICT};
    let reason: Option<String> = sqlx::query_scalar(
        "SELECT reason FROM profiled_auto_settlements
         WHERE report_id=$1 AND disposition='held' AND reason IN ($2,$3)",
    )
    .bind(result)
    .bind(VERSION_CONFLICT)
    .bind(RECEIPT_CONFLICT)
    .fetch_optional(db)
    .await?
    .flatten();
    Ok(match reason.as_deref() {
        Some(VERSION_CONFLICT) => Some(VERSION_CONFLICT),
        Some(RECEIPT_CONFLICT) => Some(RECEIPT_CONFLICT),
        _ => None,
    })
}

/// A decision on one result. `detail` can explain a return or a host refusal.
#[derive(Clone, Copy, Debug)]
pub struct Decision<'a> {
    pub task: Uuid,
    pub result: Uuid,
    pub decision: &'a str,
    pub reason: Option<&'a str>,
    pub detail: Option<&'a str>,
    pub update_from_main: Option<bool>,
}

/// Records `d`: a first decision on the result, or one that ends a hold. A
/// final decision is never replaced, and a hold never replaces a decision. A
/// result sent back for the first time adds one to the task's `returns`.
/// Returns whether it recorded anything.
pub async fn record(db: &mut PgConnection, d: &Decision<'_>, now_ms: i64) -> Result<bool> {
    let recorded = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,detail,update_from_main,decided_at_ms) \
         VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(result_id) DO UPDATE SET decision=EXCLUDED.decision,\
         reason=EXCLUDED.reason,detail=EXCLUDED.detail,update_from_main=EXCLUDED.update_from_main,\
         decided_at_ms=EXCLUDED.decided_at_ms \
         WHERE delivery_decisions.decision='held' AND EXCLUDED.decision<>'held' RETURNING result_id",
    )
    .bind(d.result)
    .bind(d.task)
    .bind(d.decision)
    .bind(d.reason)
    .bind(d.detail)
    .bind(d.update_from_main)
    .bind(now_ms)
    .fetch_optional(&mut *db)
    .await?
    .is_some();
    if recorded {
        // A completed task needs no refresh, and a replay no longer reads it.
        // Any other decision ends its place in the queue; a refresh that moved
        // the forge branch stays, since the next publication leases on it.
        sqlx::query("DELETE FROM delivery_branch_refreshes WHERE task_id=$1 AND ($2 OR requested_at_ms IS NULL)")
            .bind(d.task)
            .bind(d.decision == "completed")
            .execute(&mut *db)
            .await?;
    }
    if recorded && d.decision == "returned" {
        sqlx::query("INSERT INTO delivery_tasks(task_id,returns) VALUES($1,1) ON CONFLICT(task_id) DO UPDATE SET returns=LEAST(delivery_tasks.returns+1,1000)")
            .bind(d.task)
            .execute(&mut *db)
            .await?;
    }
    Ok(recorded)
}

/// Record a hold after locking the named result, with the digest of the
/// facts it is held under (`facts`, [`crate::delivery_store::hold_digest`]):
/// delivery announces the result again when they move. A hold placed again
/// on a result already held records its new reason and facts.
pub async fn hold(
    db: &mut PgConnection,
    (task, result): (Uuid, Uuid),
    (input, facts): (&Value, &str),
    detail: Option<&str>,
    now: i64,
) -> Result<()> {
    if matches!(
        decision(db, result).await?.as_deref(),
        Some("completed" | "returned" | "evidence_only")
    ) {
        return Err(Error::Conflict);
    }
    record(
        db,
        &Decision {
            task,
            result,
            decision: "held",
            reason: Some(text(input, "reason")?),
            detail,
            update_from_main: None,
        },
        now,
    )
    .await?;
    sqlx::query("UPDATE delivery_decisions SET reason=$2,detail=$3,facts_digest=$4 WHERE result_id=$1 AND decision='held'")
        .bind(result)
        .bind(text(input, "reason")?)
        .bind(detail)
        .bind(facts)
        .execute(db)
        .await?;
    Ok(())
}

/// Whether a validated delivery notice calls for a supervisor decision.
/// Non-delivery notifications retain their existing wake behavior.
pub async fn notification_wakes(
    db: &mut PgConnection,
    origin: Option<ResultReady>,
) -> Result<bool> {
    let Some(origin) = origin else {
        return Ok(true);
    };
    let reason: Option<String> = sqlx::query_scalar(
        "SELECT reason FROM delivery_decisions WHERE result_id=$1 AND task_id=$2 AND decision='held'",
    )
    .bind(origin.result_id)
    .bind(origin.task_id)
    .fetch_optional(db)
    .await?
    .flatten();
    Ok(reason.as_deref().is_none_or(crate::hold_notice::actionable))
}

/// The notification for a delivery event is tied to a recorded hold on its current result.
pub async fn notification(
    db: &mut PgConnection,
    port: &dyn DeliveryPort,
    origin: Option<ResultReady>,
    project: Uuid,
    input: &Value,
) -> Result<(String, String)> {
    let body = text(input, "text")?;
    let Some(origin) = origin else {
        return Ok((notify_key(text(input, "identity")?)?, body.to_owned()));
    };
    if origin.project_id != project || !port.lock_current(db, &origin).await? {
        return Err(Error::Conflict);
    }
    let reason: Option<String> = sqlx::query_scalar(
        "SELECT reason FROM delivery_decisions WHERE result_id=$1 AND task_id=$2 AND decision='held'",
    )
    .bind(origin.result_id)
    .bind(origin.task_id)
    .fetch_optional(&mut *db)
    .await?
    .flatten();
    let reason = reason.ok_or(Error::Conflict)?;
    let key = notify_key(&format!("{}:{reason}", origin.result_id))?;
    let latest = port
        .latest_in(db, origin.task_id)
        .await?
        .filter(|r| r.matches_event(&origin))
        .ok_or(Error::Conflict)?;
    let pr = crate::delivery_store::held_pr_evidence(db, origin.result_id).await?;
    let notice = delivery_notice(&origin, &latest, &reason, pr.as_deref(), body);
    // The facts every hold notice carries (spec 0021 section 5.2); the log
    // tail goes last and is cut to what the supervisor's mailbox accepts.
    let notice = crate::hold_notice::complete(
        db,
        notice,
        origin.project_id,
        origin.task_id,
        Some(origin.result_id),
    )
    .await?;
    Ok((key, notice))
}

fn delivery_notice(
    origin: &ResultReady,
    latest: &Latest,
    reason: &str,
    pr: Option<&str>,
    body: &str,
) -> String {
    let context = format!(
        "Delivery hold {reason} for project {}, task {} (revision {}), attempt {}, result {}.",
        origin.project_id, origin.task_id, origin.version, origin.attempt_id, origin.result_id
    );
    let head = if latest.head.is_empty() {
        "none recorded"
    } else {
        &latest.head
    };
    let mut evidence = format!(
        "Recorded outcome: {}. Changes from the lineage base: {}. Retained head: {head}.",
        latest.outcome, latest.changed
    );
    if let Some(pr) = pr {
        evidence.push(' ');
        evidence.push_str(pr);
    }
    // What the agent said goes with every hold: a `needs_input` hold is about it.
    let mut conclusion = latest.conclusion.trim();
    while conclusion.len() > CONCLUSION_BYTES {
        let mut end = CONCLUSION_BYTES;
        while !conclusion.is_char_boundary(end) {
            end -= 1;
        }
        conclusion = &conclusion[..end];
    }
    let conclusion = if conclusion.is_empty() {
        String::new()
    } else {
        format!("\n\nThe agent's conclusion:\n{conclusion}")
    };
    format!(
        "{context}\n{evidence}\n\n{body}{conclusion}\n\nUse task.work, task.history and the current result or check evidence to find the cause, and check whether other tasks in this project are held for the same one."
    )
}

/// The most of the agent's conclusion a hold notice quotes.
const CONCLUSION_BYTES: usize = 2048;

/// The once-only key of `supervisor.notify` in a project.
pub fn notify_key(identity: &str) -> Result<String> {
    digest(&("aq.delivery.supervisor_notify", identity))
}

/// Whether the project's supervisor was told under `key`; the row is locked
/// until the caller's transaction ends.
pub async fn told(db: &mut PgConnection, project: Uuid, key: &str) -> Result<bool> {
    let row: Option<Uuid> = sqlx::query_scalar("SELECT message_id FROM delivery_notifications WHERE project_id=$1 AND identity_digest=$2 FOR UPDATE")
        .bind(project)
        .bind(key)
        .fetch_optional(db)
        .await?;
    Ok(row.is_some())
}

/// Records that `message` told the project's supervisor under `key`, in the
/// transaction that sends it.
pub async fn record_told(
    db: &mut PgConnection,
    project: Uuid,
    key: &str,
    message: Uuid,
    now_ms: i64,
) -> Result<()> {
    sqlx::query("INSERT INTO delivery_notifications(project_id,identity_digest,message_id,notified_at_ms) VALUES($1,$2,$3,$4)")
        .bind(project)
        .bind(key)
        .bind(message)
        .bind(now_ms)
        .execute(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_notice_preserves_context_evidence_and_retry_guidance() {
        let origin = ResultReady {
            task_id: Uuid::from_u128(1),
            project_id: Uuid::from_u128(2),
            attempt_id: Uuid::from_u128(3),
            result_id: Uuid::from_u128(4),
            version: 5,
        };
        for (head, changed, pr, expected_evidence) in [
            (
                "",
                false,
                None,
                "Recorded outcome: success. Changes from the lineage base: false. Retained head: none recorded.",
            ),
            (
                "retained-head",
                true,
                Some("PR evidence."),
                "Recorded outcome: success. Changes from the lineage base: true. Retained head: retained-head. PR evidence.",
            ),
        ] {
            let latest = Latest {
                workspace_id: Uuid::from_u128(6),
                project_id: origin.project_id,
                attempt_id: origin.attempt_id,
                result_id: origin.result_id,
                outcome: "success".into(),
                changed,
                head: head.into(),
                base: String::new(),
                conclusion: String::new(),
            };
            let expected = format!(
                "Delivery hold checks_failed for project {}, task {} (revision 5), attempt {}, result {}.\n{expected_evidence}\n\nInspect the failed check.\n\nUse task.work, task.history and the current result or check evidence to find the cause, and check whether other tasks in this project are held for the same one.",
                origin.project_id, origin.task_id, origin.attempt_id, origin.result_id,
            );
            assert_eq!(
                delivery_notice(
                    &origin,
                    &latest,
                    "checks_failed",
                    pr,
                    "Inspect the failed check."
                ),
                expected
            );
            // A needs_input hold quotes what the agent said, bounded.
            let said = Latest {
                conclusion: format!("Outcome: blocked\n{}", "é".repeat(2000)),
                ..latest
            };
            let notice = delivery_notice(&origin, &said, "needs_input", pr, "Held.");
            let quoted = notice.split("The agent's conclusion:\n").nth(1).unwrap();
            assert!(quoted.starts_with("Outcome: blocked\n"));
            assert!(quoted.len() < CONCLUSION_BYTES + 300);
        }
    }

    #[test]
    fn a_decided_result_answers_its_own_outcome_again_and_refuses_the_other() {
        let completed = Some(answer("completed"));
        assert_eq!(already("work.complete", Some("completed")), completed);
        assert_eq!(
            already("work.return", Some("returned")),
            Some(answer("returned"))
        );
        let stale = Some(refused("stale_result"));
        assert_eq!(already("work.complete", Some("returned")), stale);
        assert_eq!(already("work.return", Some("completed")), stale);
        for command in ["work.complete", "work.return"] {
            assert_eq!(already(command, Some("held")), None);
            assert_eq!(already(command, None), None);
        }
    }

    #[test]
    fn a_settlement_answers_once_it_is_known_and_stays_pending_otherwise() {
        assert_eq!(
            already("work.complete", Some("evidence_only")),
            Some(refused("stale_result"))
        );
        assert_eq!(
            settled("work.complete", Settled::EvidenceOnly),
            Some((refused("stale_result"), None))
        );
        let completed = settled("work.complete", Settled::Completed);
        assert_eq!(completed, Some((answer("completed"), Some("completed"))));
        let returned = settled("work.return", Settled::Returned);
        assert_eq!(returned, Some((answer("returned"), Some("returned"))));
        for command in ["work.complete", "work.return"] {
            let stale = settled(command, Settled::Stale);
            assert_eq!(stale, Some((refused("stale_result"), None)));
            assert_eq!(settled(command, Settled::Pending), None);
        }
        // A refused completion is answered at once; its hold is already recorded.
        let refusal = settled("work.complete", Settled::NotDeliverable);
        assert_eq!(refusal, Some((refused("stale_result"), None)));
        // A settlement that answers for the other command is never taken as this one's.
        assert_eq!(settled("work.complete", Settled::Returned), None);
        assert_eq!(settled("work.return", Settled::Completed), None);
    }

    #[test]
    fn the_notify_key_is_the_identity_alone() {
        let key = notify_key("result-1").unwrap();
        assert!(key.starts_with("sha256:") && key.len() == 71);
        assert_eq!(notify_key("result-1").unwrap(), key);
        assert_ne!(notify_key("result-2").unwrap(), key);
    }
}
