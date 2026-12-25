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

fn review_subject(project: Uuid, identity: Uuid, reason: &str) -> String {
    Uuid::new_v5(
        &identity,
        format!("aq.hold-review/{project}/{reason}").as_bytes(),
    )
    .to_string()
}

fn action(reason: &str) -> &'static str {
    match reason {
        "upstream" => "review_prerequisite",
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

const PRIOR_EXECUTION_UNCERTAIN: &str = "replacement_prior_execution_uncertain";

/// An unproven stop (`verify_stop`) whose node rebooted: name the exact
/// missing evidence, its owner and the command that supplies it, or that AQ
/// records the proven stop itself, instead of asking the worker every pass.
async fn stop_evidence(pool: &PgPool, value: &mut Value, now_ms: i64) -> sqlx::Result<()> {
    use aq_machine_control::lost::reboot::Evidence;
    let Some(attempt) = value
        .get_mut("attempt_id")
        .map(Value::take)
        .and_then(|v| serde_json::from_value::<Uuid>(v).ok())
    else {
        return Ok(());
    };
    if let Some(map) = value.as_object_mut() {
        map.remove("attempt_id");
    }
    let mut conn = pool.acquire().await?;
    let evidence =
        aq_machine_control::lost::reboot::evidence(&mut conn, attempt, now_ms.max(0) as u64).await;
    let evidence = match evidence {
        Ok(Some(evidence)) => evidence,
        Ok(None) => return Ok(()),
        Err(aq_machine_control::Error::Db(error)) => return Err(error),
        Err(_) => return Ok(()),
    };
    match &evidence {
        Evidence::Missing(gap) => {
            value["owner"] = json!(gap.owner);
            value["action"] = json!("supply_stop_evidence");
        }
        Evidence::Proven(_) => {
            value["owner"] = json!("aq_server");
            value["action"] = json!("record_reboot_stop");
        }
    }
    value["stop_evidence"] = evidence.view();
    Ok(())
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
        if r.get::<&str, _>("blocker") == PRIOR_EXECUTION_UNCERTAIN {
            value["attempt_id"] = json!(r.get::<Uuid, _>("attempt_id"));
        }
        stamp(&mut value, "last_progress_at", r.get("progress"));
        stamp(&mut value, "last_checked_at", r.get("last_checked_at_ms"));
        stamp(&mut value, "blocked_since", r.get("blocked_since"));
        Some(value)
    });
    if let Some(value) = attempt.as_mut() {
        stop_evidence(pool, value, now_ms).await?;
    }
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
        sqlx::query_as(include_str!("recovery/hold.sql"))
            .bind(project)
            .bind(task)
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
        None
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
