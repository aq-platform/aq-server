//! A slot the worker no longer reports held cannot be diagnosed: its journal
//! is no longer reachable through the hold. Instead of the bare
//! `slot_not_reported_held`, show the attempt's last known evidence (its
//! newest verified held-slot diagnosis, its stop and the server's settlement of
//! the stopped attempt) and the next action that applies.
use super::*;

/// What a supervisor or owner can read and do for the freed slot's attempt.
pub(super) async fn evidence(
    conn: &mut PgConnection,
    target: &Target,
    operation: Uuid,
) -> Result<Value> {
    let attempt = target.expected_attempt_id;
    let row = sqlx::query(
        "SELECT a.holds_task,h.state->>'status' AS status,h.state#>>'{stop,kind}' AS stop,
                h.state#>>'{effects,kind}' AS effects,h.state#>>'{retention,kind}' AS retention,
                (SELECT (convert_from(s.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint
                   FROM profiled_stopped_receipts s WHERE s.attempt_id=a.attempt_id) AS stopped_at_ms,
                EXISTS(SELECT 1 FROM profiled_result_reports r WHERE r.attempt_id=a.attempt_id) AS reported,
                EXISTS(SELECT 1 FROM profiled_stopped_dispositions d WHERE d.attempt_id=a.attempt_id) AS abandoned
         FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         WHERE a.attempt_id=$1 AND a.node_id=$2",
    )
    .bind(attempt)
    .bind(target.node_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(
            json!({"attempt_id": attempt, "next_action": {"code": "none",
            "detail": "No profiled attempt of this node matches the target."}}),
        );
    };
    let journal: Option<(Uuid, DbJson<Value>, Option<i64>)> = sqlx::query_as(
        "SELECT operation_id,result,received_at_ms FROM held_slot_diagnostics
         WHERE node_id=$1 AND target->>'expected_attempt_id'=$2::text
           AND result IS NOT NULL AND operation_id<>$3
         ORDER BY received_at_ms DESC NULLS LAST LIMIT 1",
    )
    .bind(target.node_id)
    .bind(attempt.to_string())
    .bind(operation)
    .fetch_optional(&mut *conn)
    .await?;
    let journal = journal.map(|(id, DbJson(mut result), received)| {
        // As in the diagnosis read: name only the fact that a slot was reused.
        if let Some(evidence) = result
            .pointer_mut("/diagnosis/available_slot")
            .and_then(Value::as_object_mut)
        {
            let reused = evidence
                .remove("reused_by_attempt_id")
                .is_some_and(|id| !id.is_null());
            evidence.insert("slot_reused".into(), json!(reused));
        }
        json!({"operation_id": id, "result": result, "received_at_ms": received})
    });
    let settled: bool =
        sqlx::query_scalar("SELECT to_regclass('stopped_attempt_settlements') IS NOT NULL")
            .fetch_one(&mut *conn)
            .await?;
    let settlement: Option<Value> = if settled {
        sqlx::query_scalar(
            "SELECT jsonb_build_object('trigger',trigger,'effects_disposition',effects_disposition,
                'source_disposition',source_disposition,'evidence',evidence,
                'recorded_at_ms',recorded_at_ms,'updated_at_ms',updated_at_ms)
             FROM stopped_attempt_settlements WHERE attempt_id=$1",
        )
        .bind(attempt)
        .fetch_optional(&mut *conn)
        .await?
    } else {
        None
    };
    let facts = Facts {
        holds_task: row.try_get("holds_task")?,
        status: row.try_get("status")?,
        stop: row.try_get("stop")?,
        effects: row.try_get("effects")?,
        retention: row.try_get("retention")?,
        reported: row.try_get("reported")?,
        abandoned: row.try_get("abandoned")?,
    };
    let (code, detail) = facts.next_action(settlement.as_ref());
    Ok(json!({
        "attempt_id": attempt, "holds_task": facts.holds_task, "status": facts.status,
        "stop": facts.stop, "stopped_at_ms": row.try_get::<Option<i64>, _>("stopped_at_ms")?,
        "result_reported": facts.reported, "abandoned": facts.abandoned,
        "effects": facts.effects, "retention": facts.retention,
        "last_journal_diagnosis": journal, "stopped_settlement": settlement,
        "next_action": {"code": code, "detail": detail},
    }))
}

struct Facts {
    holds_task: bool,
    status: Option<String>,
    stop: Option<String>,
    effects: Option<String>,
    retention: Option<String>,
    reported: bool,
    abandoned: bool,
}

impl Facts {
    fn next_action(&self, settlement: Option<&Value>) -> (&'static str, &'static str) {
        let is = |value: &Option<String>, expected: &str| value.as_deref() == Some(expected);
        let source = settlement.and_then(|s| s["source_disposition"].as_str());
        let effects = settlement.and_then(|s| s["effects_disposition"].as_str());
        if !self.holds_task || self.abandoned {
            (
                "none",
                "The attempt no longer holds its task; nothing is owed for this slot.",
            )
        } else if is(&self.effects, "quiescent") && is(&self.retention, "retained") {
            (
                "task.retry",
                "Effects and source are settled: task.retry (or ordinary scheduling) replaces this attempt without attempt.abandon.",
            )
        } else if !(is(&self.status, "finished") && is(&self.stop, "stopped")) {
            (
                "attempt.show",
                "The worker no longer reports this slot held, but the attempt's stop is not proven. Read attempt.show and its recovery notice; a verified Stopped receipt or a lost-attempt release from the worker settles it.",
            )
        } else if self.reported && settlement.is_none() {
            (
                "await_result_settlement",
                "The attempt reported a result. Its result settlement owns effects and source; when that result names no pending effect, the server settles them from the operation ledger and aq-git on its next reconcile pass. Read attempt.show for replacement.blockers.",
            )
        } else if effects == Some("in_flight") {
            (
                "await_operation_dispatch",
                "An AQ operation of the attempt is still being dispatched; the server settles its effects once that operation is final.",
            )
        } else if source == Some("task_branch_missing") {
            (
                "attempt.show",
                "The attempt's task branch is missing in aq-git and no merge into main or open pull request records its head. The server reads aq-git again on each pass; restore the branch or decide on the lineage.",
            )
        } else if source == Some("task_branch_binding_changed") {
            (
                "attempt.abandon",
                "The repository binding was replaced or narrowed after the attempt launched, so aq-git refuses its task branch and its result can never be confirmed. Save anything needed from the branch, then attempt.abandon ends the lineage.",
            )
        } else if source == Some("source_unavailable") {
            (
                "attempt.abandon",
                "Effects are settled, but no retained checkpoint, task branch or verified input export exists for this attempt; only attempt.abandon (a fresh lineage) can end it.",
            )
        } else {
            (
                "await_server_settlement",
                "The worker freed the slot after a verified stop. The server settles the attempt's effects and source on its next reconcile pass; read attempt.show for stopped_settlement and replacement.blockers.",
            )
        }
    }
}
