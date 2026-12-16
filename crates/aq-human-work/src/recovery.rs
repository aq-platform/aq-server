//! Work inspector recovery information. A verification time is not progress.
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

fn action(reason: &str) -> &'static str {
    match reason {
        "upstream" => "review_prerequisite",
        "merged_graph_version_conflict" => "review_merged_work_against_current_task_version",
        "merged_policy_review" => "review_policy_for_verified_merge",
        "replacement_project_revision_changed" => "review_project_revision",
        "policy" | "delivery_policy_held" => "review_delivery_policy",
        "not_mergeable" => "verify_pull_request_and_checks",
        "stopped_claim" => "reconcile_stopped_attempt",
        "route_tool_unavailable" | "hosted_workspace_capacity_unavailable" => {
            "verify_environment_and_worker"
        }
        _ if reason.contains("environment") => "verify_environment_and_worker",
        _ => "review_current_hold",
    }
}

type Review = (String, String, i64, Option<i64>);

pub async fn read(
    pool: &PgPool,
    project: Uuid,
    task: Uuid,
    now_ms: i64,
    held: bool,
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
    let mut attempt = row.and_then(|r| {
        let next = time(r.get("next_check_at_ms"))?;
        let mut value = json!({
            "owner": r.get::<String, _>("owner"),
            "action": r.get::<String, _>("action"),
            "next_check_at": next,
        });
        if let Some(id) = r.get::<Option<Uuid>, _>("decision_id") {
            value["owner_decision"] = json!(id);
        }
        stamp(&mut value, "last_progress_at", r.get("progress"));
        stamp(&mut value, "last_checked_at", r.get("last_checked_at_ms"));
        stamp(&mut value, "blocked_since", r.get("blocked_since"));
        Some(value)
    });
    // Preserve actionable, current worker and owner handoffs. A verified
    // merge can supersede generic retry advice when the ledger agrees.
    if !held
        || attempt
            .as_ref()
            .is_some_and(|v| merged.is_none() || v.get("owner_decision").is_some())
    {
        return Ok(attempt);
    }
    let review: Option<Review> = sqlx::query_as(include_str!("recovery/review_schedule.sql"))
        .bind(project.to_string())
        .bind(task.to_string())
        .fetch_optional(pool)
        .await?;
    if let Some((owner, reason, ms, since)) = review
        && (attempt.is_none() || merged.as_deref() == Some(reason.as_str()))
        && let Some(next) = time(ms)
    {
        let v = attempt.get_or_insert_with(|| json!({}));
        v["owner"] = json!(owner);
        v["action"] = json!(action(&reason));
        v["next_check_at"] = json!(next);
        if v.get("blocked_since").is_none() {
            stamp(v, "blocked_since", since);
        }
    }
    Ok(attempt)
}
