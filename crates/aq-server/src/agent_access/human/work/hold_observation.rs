//! The optional owner-facing observation. This read does not drive delivery,
//! release an attempt, or schedule a retry.
use super::*;
use aq_human_work::hold_observation::*;
use sqlx::postgres::PgRow;

const EVIDENCE: &str = include_str!("hold_observation.sql");

pub(super) async fn read(
    task: &TaskWork<'_>,
    actor: Uuid,
    data: &Value,
    owner_retry: Option<Uuid>,
    now: i64,
) -> Option<Value> {
    let binding = &task.record.binding;
    let attempt = id(&data["execution"]["attempt_id"]);
    let readiness = &data["readiness"];
    let reasons = readiness["reasons"].as_array()?;
    let launch_retry = reasons.iter().find(|r| r["code"] == "launch_retry_backoff");
    let retry_attempt = launch_retry.and_then(|r| id(&r["attempt_id"]));
    let result = tokio::time::timeout(
        Duration::from_millis(500),
        sqlx::query(EVIDENCE)
            .bind(task.project)
            .bind(task.id)
            .bind(binding.graph_workspace_id)
            .bind(attempt)
            .bind(binding.repository_id)
            .bind(i64::try_from(binding.repository_binding_generation).ok()?)
            .bind(data["version"].as_str()?.parse::<i64>().ok()?)
            .bind(now)
            .bind(retry_attempt)
            .bind(actor)
            .bind(owner_retry)
            .fetch_one(task.pool),
    )
    .await
    .ok()
    .and_then(|result| {
        result
            .inspect_err(|error| {
                tracing::debug!(task = %task.id, %error, "Work hold evidence unavailable");
            })
            .ok()
    });
    let dependency = dependency(readiness, now);
    let Some(row) = result else {
        return dependency;
    };
    let forge = forge(&row, now);
    let finished = positive(row.get("finished_at_ms"));
    if let Some(missing) = forge
        .as_ref()
        .filter(|fact| fact["code"] == "branch_missing" && fact["freshness"] == "current")
    {
        return Some(with_time(
            missing.clone(),
            "implementation_finished_at_ms",
            finished,
        ));
    }
    let approval = approval(task.state, &row, actor)
        .or_else(|| workspace_approval(reasons, attempt, row.get("report_id")));
    if let Some(approval) = approval {
        return Some(with_time(
            approval,
            "implementation_finished_at_ms",
            finished,
        ));
    }
    let recovery = recovery(&row, launch_retry, now);
    let facts = match (forge, recovery) {
        (Some(forge), Some(recovery))
            if forge["freshness"] == "stale" && recovery["freshness"] == "current" =>
        {
            Some(recovery)
        }
        (forge, recovery) => forge.or(recovery),
    };
    let observed = facts
        .filter(|fact| {
            dependency.is_none()
                || (fact["freshness"] == "current" && fact["code"] != "recovery_retry_scheduled")
        })
        .or(dependency)
        .or_else(|| result_wait(&row, readiness, reasons, now))?;
    Some(with_time(
        observed,
        "implementation_finished_at_ms",
        finished,
    ))
}

fn approval(state: &AppState, row: &PgRow, actor: Uuid) -> Option<Value> {
    let (id, kind, at, visible) = if let Some(id) = row.get::<Option<Uuid>, _>("review_id") {
        let requester = row.get::<Uuid, _>("requester_id");
        let visible = state.config.reviews.as_ref().is_some_and(|keys| {
            crate::reviews::Service::new(state.clone(), keys.clone())
                .work_decision_visible(row, id, requester, actor)
        });
        (id, "review", row.get("submitted_at_ms"), visible)
    } else {
        (
            row.get::<Option<Uuid>, _>("playbook_id")?,
            "playbook",
            row.get("decision_at_ms"),
            true,
        )
    };
    let mut fact = observation(
        "owner_approval",
        "project_owner",
        "An owner decision is required to continue.",
        at,
    );
    if visible {
        fact["decision_id"] = json!(id);
        fact["decision_kind"] = json!(kind);
    }
    Some(fact)
}

fn forge(row: &PgRow, now: i64) -> Option<Value> {
    let code = row.get::<Option<&str>, _>("forge_code")?;
    let (owner, message) = match code {
        "checks_running" => (
            "ci",
            "Required checks are running on the tracked pull request head.",
        ),
        "merge_queued" => (
            "merge_queue",
            "The tracked pull request has a live merge queue entry.",
        ),
        "branch_missing" => (
            "repository_maintainer",
            "The tracked pull request branch is missing. Delivery needs intervention.",
        ),
        _ => return None,
    };
    let at = positive(row.get("forge_at_ms"))?;
    let expiry = positive(row.get("valid_until_ms"));
    if code != "branch_missing" && expiry.is_none() {
        return None;
    }
    let mut fact = observation(code, owner, message, Some(at));
    if row.get::<bool, _>("forge_stale") || now < at || expiry.is_some_and(|expiry| now >= expiry) {
        fact["freshness"] = json!("stale");
    }
    if let Some(url) = row.get::<Option<&str>, _>("pr_url").and_then(pr_url) {
        fact["pr_url"] = json!(url);
    }
    if let Some(checks) = row.get::<Option<Value>, _>("checks")
        && let (Some(passed), Some(total)) = (checks["passed"].as_u64(), checks["total"].as_u64())
        && passed <= total
        && total > 0
    {
        fact["checks"] = json!({"passed": passed, "total": total});
    }
    if let Some(position) = positive(row.get("queue_position")).filter(|_| code == "merge_queued") {
        fact["queue_position"] = json!(position);
    }
    Some(with_time(fact, "valid_until_ms", expiry))
}

fn pr_url(url: &str) -> Option<String> {
    if url.len() > 2048 || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let parsed = reqwest::Url::parse(url).ok()?;
    (matches!(parsed.scheme(), "http" | "https")
        && parsed.has_host()
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none())
    .then(|| parsed.to_string())
}
