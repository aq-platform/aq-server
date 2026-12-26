//! Delivery evidence for the project task work view.
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

pub fn completion_wait(graph: Option<Value>, delivery: Option<Value>) -> Option<Value> {
    if delivery
        .as_ref()
        .is_some_and(|wait| wait["code"] == "delivery_settlement_grant_required")
    {
        delivery
    } else {
        graph.or(delivery)
    }
}

/// Show the current delivery decision or the policy that can decide an open result.
pub async fn waiting(
    pool: &PgPool,
    namespace: Option<(Uuid, i64)>,
    h: &crate::Hold,
    at_ms: i64,
) -> Option<Value> {
    use aq_playbook_domain::delivery_store as store;
    let mut db = pool.acquire().await.ok()?;
    if let Some(hold) = completion_hold(&mut db, h.attempt_id).await {
        return Some(hold);
    }
    if let Some(namespace) = namespace
        && let Ok(Some((result, operation, command, grant_current))) =
            store::settlement_wait(&mut db, namespace, h.attempt_id, at_ms).await
    {
        let (code, owner, trigger, message) = if grant_current {
            (
                "delivery_settlement_pending",
                "aq_delivery",
                "delivery_reconciliation",
                format!(
                    "AQ delivery will recheck the admitted {command} decision for this result."
                ),
            )
        } else {
            (
                "delivery_settlement_grant_required",
                "delivery_policy_owner",
                "scoped_delivery_authorization",
                format!(
                    "The delivery policy owner must restore authority for the admitted {command} decision."
                ),
            )
        };
        return Some(
            json!({"code": code, "attempt_id": h.attempt_id, "result_id": result,
            "operation_id": operation, "blocker_owner": owner, "wake_condition": trigger, "message": message}),
        );
    }
    if let Ok(Some((result, retained, quiescent))) = store::rework_wait(&mut db, h.attempt_id).await
    {
        let mut waiting = rework(h.attempt_id, result, retained, quiescent);
        if let Ok(Some(evidence)) = sqlx::query_scalar::<_, Value>(
            "SELECT evidence FROM profiled_auto_settlements WHERE report_id=$1 AND reason='return_harness_ineligible'",
        ).bind(result).fetch_optional(&mut *db).await {
            waiting["return_fallback"] = evidence["return_fallback"].clone();
            if let (Some(message), Some(detail)) = (waiting["message"].as_str(), evidence["detail"].as_str()) {
                waiting["message"] = json!(format!("{message} {detail}"));
            }
        }
        return Some(waiting);
    }
    let (result, hold) = store::result_wait(&mut db, h.attempt_id).await.ok()??;
    if hold.is_some() && store::hold_overridden(&mut db, h.attempt_id).await.ok()? {
        return None;
    }
    if let Some(reason) = hold {
        let evidence = if reason == "publication_stuck" {
            store::publication_refusal(&mut db, result).await
        } else if reason == "publication_refused" {
            store::preflight_refusal(&mut db, result).await
        } else if reason == aq_playbook_domain::delivery_decisions::PR_IN_MERGE_QUEUE {
            store::queue_hold_detail(&mut db, result).await
        } else {
            store::held_pr_evidence(&mut db, result).await
        }
        .ok()
        .flatten();
        let mut shown = crate::delivery_hold(h, result, &reason, evidence.as_deref());
        // The log tail is read for the supervisor, cut to the message limit; a read that fails shows none.
        if let (true, Some(Value::String(message)), Ok(Some(log))) = (
            evidence.is_some(),
            shown.get_mut("message"),
            store::held_check_log(&mut db, result).await,
        ) {
            *message = store::with_log(std::mem::take(message), &log);
        }
        return Some(shown);
    }
    let active = match namespace {
        Some(namespace) => store::active_for_attempt(&mut db, namespace, h.attempt_id)
            .await
            .ok()?,
        None => false,
    };
    let mut waiting = crate::result_waiting(h.attempt_id, result, active);
    let detail = match store::checking_pr(&mut db, result).await {
        Ok(Some(check)) => Some(check),
        _ => match store::publication_refusal(&mut db, result).await {
            Ok(Some(refusal)) => Some(refusal),
            // Task 2c3d4e5f: the stage that has not run, with a stable code.
            _ => store::published_without_pull_request(&mut db, result)
                .await
                .ok()
                .flatten()
                .inspect(|_| {
                    waiting["reason_code"] = json!(store::PUBLISHED_WITHOUT_PULL_REQUEST);
                }),
        },
    };
    if let Some(detail) = detail
        && let Some(Value::String(message)) = waiting.get_mut("message")
    {
        message.push(' ');
        message.push_str(&detail);
    }
    Some(waiting)
}

async fn completion_hold(db: &mut sqlx::PgConnection, attempt: Uuid) -> Option<Value> {
    let (result, reason): (Uuid, String) = sqlx::query_as(
        "SELECT s.report_id,COALESCE(s.evidence->>'cause',s.reason)
         FROM profiled_auto_settlements s JOIN profiled_result_heads h USING(attempt_id,report_id)
         WHERE s.attempt_id=$1 AND s.disposition='held'
           AND s.reason IN ('delivery_result_not_deliverable','source_not_retained','effects_unknown')",
    )
    .bind(attempt)
    .fetch_optional(db)
    .await
    .ok()??;
    let (message, missing) = match reason.as_str() {
        "source_not_retained" | "no_source_receipt" => (
            "AQ is holding completion until it can confirm the result's source retention. Inspect a reported receipt with source.transfer.show.",
            Some("retained_source"),
        ),
        "effects_unknown" => (
            "AQ is holding completion until it can reconcile the stopped attempt's outstanding effects.",
            Some("quiescent_effects"),
        ),
        "delivery_evidence_missing" => (
            "AQ is holding completion until it can confirm publication or merge of the result.",
            None,
        ),
        _ => (
            "AQ is holding completion because the result did not succeed.",
            None,
        ),
    };
    let mut ready = json!({"code":"result_ready", "attempt_id":attempt,
        "result_id":result, "message":message});
    if let Some(missing) = missing {
        ready["missing_evidence"] = json!([missing]);
    }
    Some(ready)
}

fn rework(attempt: Uuid, result: Uuid, retained: bool, quiescent: bool) -> Value {
    let missing: Vec<_> = [
        ("retained_source", retained),
        ("quiescent_effects", quiescent),
    ]
    .into_iter()
    .filter_map(|(name, present)| (!present).then_some(name))
    .collect();
    let (code, owner, wake, message) = if missing.is_empty() {
        (
            "replacement_facts_ready",
            "aq_scheduler",
            "worker_poll",
            "AQ has the stopped attempt's retained source and quiescent effects. It reassesses retry limits and placement on worker polls.",
        )
    } else {
        (
            "replacement_facts_pending",
            "aq_settlement",
            "replacement_evidence_reconciliation",
            "AQ settlement will recheck the missing evidence for this returned result.",
        )
    };
    json!({"code": code, "attempt_id": attempt, "result_id": result, "missing_evidence": missing,
        "blocker_owner": owner, "wake_condition": wake, "message": message})
}

/// An optional read of the recorded result, restricted to the same claim as
/// the budget hold. Readiness stays available if the detail cannot be read.
pub(super) async fn budget_evidence(
    pool: &PgPool,
    project: Uuid,
    task: Uuid,
    attempt: Uuid,
) -> Option<String> {
    let mut db = pool.acquire().await.ok()?;
    aq_playbook_domain::delivery_store::returned_result_evidence(&mut db, project, task, attempt)
        .await
        .ok()?
}
