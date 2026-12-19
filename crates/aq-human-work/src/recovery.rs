//! Work inspector recovery information. A verification time is not progress.
pub mod notice;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;

fn time(ms: i64) -> Option<String> {
    Some(DateTime::<Utc>::from_timestamp_millis(ms)?.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn stamp(value: &mut Value, key: &str, ms: Option<i64>) {
    if let Some(ts) = ms.filter(|ms| *ms > 0).and_then(time) {
        value[key] = json!(ts);
    }
}

const DRAFT_REVIEW: &str = "reconciled_receipts_draft_dependency";

fn review_subject(project: Uuid, identity: Uuid, reason: &str) -> String {
    Uuid::new_v5(
        &identity,
        format!("aq.hold-review/{project}/{reason}").as_bytes(),
    )
    .to_string()
}

// Match the observer's first visible, unsatisfied local draft. A replacement
// gate must never inherit an escalation against the old one.
fn draft_subject(project: Uuid, readiness: &Value) -> Option<String> {
    if readiness["state"] != "waiting" {
        return None;
    }
    let gate = readiness["blockers"]
        .as_array()?
        .iter()
        .filter(|b| b["satisfied"] == false && b["task_state"] == "draft")
        .filter_map(|b| b["id"].as_str()?.parse::<Uuid>().ok())
        .min()?;
    Some(review_subject(project, gate, DRAFT_REVIEW))
}

fn action(reason: &str) -> &'static str {
    match reason {
        DRAFT_REVIEW => "review_draft_after_receipt_reconciliation",
        "upstream" => "review_prerequisite",
        "replacement_result_retry_required" => "review_retained_result_before_retry",
        "pickup" => "verify_pickup",
        "merged_graph_version_conflict" => "review_merged_work_against_current_task_version",
        "merged_policy_review" => "review_policy_for_verified_merge",
        "replacement_project_revision_changed" => "review_project_revision",
        "policy" | "delivery_policy_held" => "review_delivery_policy",
        "not_mergeable" => "verify_pull_request_and_checks",
        "stall_quarantined" => "verify_disposition_and_protected_delivery",
        "stopped_claim" => "reconcile_stopped_attempt",
        "route_tool_unavailable" | "hosted_workspace_capacity_unavailable" => {
            "verify_environment_and_worker"
        }
        _ if reason.contains("environment") => "verify_environment_and_worker",
        _ => "review_current_hold",
    }
}

type Review = (String, String, i64, Option<i64>, Option<i64>, bool);

pub async fn read(
    pool: &PgPool,
    project: Uuid,
    task: Uuid,
    now_ms: i64,
    readiness: &Value,
) -> sqlx::Result<Option<Value>> {
    let row = sqlx::query(include_str!("recovery/attempt.sql"))
        .bind(project)
        .bind(task)
        .bind(now_ms)
        .fetch_optional(pool)
        .await?;
    let merged = row
        .as_ref()
        .and_then(|r| r.get::<Option<String>, _>("merged"));
    let mut attempt = row.as_ref().and_then(|r| {
        let next = time(r.get("next_check_at_ms"))?;
        let mut value = json!({
            "owner": r.get::<String, _>("owner"),
            "action": r.get::<String, _>("action"),
            "next_check_at": next,
        });
        if let Some(id) = r.get::<Option<Uuid>, _>("decision_id") {
            value["owner_decision"] = json!(id);
        } else if value["owner"] == "project_supervisor"
            && r.get::<&str, _>("blocker") == "delivery_policy_held"
            && matches!(
                value["action"].as_str(),
                Some("inspect_retry_exhaustion" | "review_delivery_policy")
            )
        {
            // Existing schedules can still contain the old generic budget advice.
            let reason = r.get::<Option<&str>, _>("delivery_reason");
            value["action"] = json!(if reason == Some("not_mergeable") {
                action("not_mergeable")
            } else {
                action("delivery_policy_held")
            });
        }
        if let Some(status) = r.get::<Option<&str>, _>("source_handoff") {
            value["source_handoff"] = json!(status);
            if notice::inspect_handoff(status) && value.get("owner_decision").is_none() {
                value["inspection"] = json!("attempt.source_handoff.show");
            }
        }
        stamp(&mut value, "last_progress_at", r.get("progress"));
        stamp(&mut value, "last_checked_at", r.get("last_checked_at_ms"));
        stamp(&mut value, "blocked_since", r.get("blocked_since"));
        Some(value)
    });
    // Escalating a review does not replace a worker, delivery or owner handoff.
    if attempt
        .as_ref()
        .is_some_and(|v| v["owner"] != "project_supervisor" || v.get("owner_decision").is_some())
    {
        return Ok(attempt);
    }
    let held = readiness["state"] == "held";
    let unscheduled = held && attempt.is_none();
    let ready_for_pickup = readiness["state"] == "ready" && attempt.is_none();
    let hold: Option<(Uuid, String, Option<i64>)> = if unscheduled {
        let reason = &readiness["reasons"][0];
        let retained = (reason["hold_reason"] == "replacement_result_retry_required")
            .then(|| reason["result_id"].as_str()?.parse::<Uuid>().ok())
            .flatten();
        sqlx::query_as(include_str!("recovery/hold.sql"))
            .bind(project)
            .bind(task)
            .bind(retained)
            .fetch_optional(pool)
            .await?
    } else {
        None
    };
    // Match the same hold, report or stopped attempt as followthrough::holds::review.
    let review_key = if let Some((identity, reason, _)) = &hold {
        Some((review_subject(project, *identity, reason), reason.as_str()))
    } else if held {
        row.as_ref().map(|r| {
            let identity: Uuid = r.get("identity");
            let reason = merged.as_deref().unwrap_or_else(|| r.get("reason"));
            (review_subject(project, identity, reason), reason)
        })
    } else {
        draft_subject(project, readiness).map(|id| (id, DRAFT_REVIEW))
    };
    if !held && review_key.is_none() && !ready_for_pickup {
        return Ok(attempt);
    }
    let review: Option<Review> = sqlx::query_as(include_str!("recovery/review_schedule.sql"))
        .bind(project.to_string())
        .bind(task.to_string())
        .bind(review_key.as_ref().map(|k| &k.0))
        .bind(review_key.as_ref().map(|k| k.1))
        .bind(unscheduled)
        .bind(ready_for_pickup)
        .fetch_optional(pool)
        .await?;
    if let Some((owner, reason, ms, since, reviewed, direct)) = review
        && (attempt.is_none() || merged.is_some() || owner == "global_supervisor")
        && let Some(next) = time(ms)
    {
        let v = attempt.get_or_insert_with(|| json!({}));
        v["owner"] = json!(owner);
        if merged.is_some() || v.get("action").is_none() {
            v["action"] = json!(action(&reason));
        }
        v["next_check_at"] = json!(next);
        if v.get("last_checked_at").is_none() {
            stamp(v, "last_checked_at", reviewed);
        }
        if v.get("blocked_since").is_none() {
            stamp(v, "blocked_since", since);
        }
        if direct && let Some((_, _, progress)) = hold {
            stamp(v, "last_progress_at", progress);
        }
    }
    Ok(attempt)
}
