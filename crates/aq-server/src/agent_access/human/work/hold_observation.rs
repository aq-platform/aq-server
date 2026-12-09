//! The optional owner-facing observation. This read does not drive delivery,
//! release an attempt, or schedule a retry.
use super::*;
use sqlx::postgres::PgRow;

const EVIDENCE: &str = include_str!("hold_observation.sql");

pub(super) async fn read(
    task: &TaskWork<'_>,
    actor: Uuid,
    data: &Value,
    now: i64,
) -> Option<Value> {
    let binding = &task.record.binding;
    let attempt = id(&data["execution"]["attempt_id"]);
    let readiness = &data["readiness"];
    let reasons = readiness["reasons"].as_array()?;
    let launch_retry = reasons.iter().find(|r| r["code"] == "launch_retry_backoff");
    let retry_attempt = launch_retry.and_then(|r| id(&r["attempt_id"]));
    let owner_retry = reasons
        .iter()
        .find(|reason| {
            matches!(
                reason["code"].as_str(),
                Some("owner_retry_pending" | "owner_retry_evidence_wait_expired")
            )
        })
        .and_then(|reason| id(&reason["operation_id"]));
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

fn id(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
}

fn positive(value: Option<i64>) -> Option<i64> {
    value.filter(|value| *value > 0)
}

fn with_time(mut fact: Value, key: &str, time: Option<i64>) -> Value {
    if let Some(time) = positive(time) {
        fact[key] = json!(time);
    }
    fact
}

fn observation(code: &str, owner: &str, message: &str, observed: Option<i64>) -> Value {
    with_time(
        json!({"code":code,"freshness":"current","blocker_owner":owner,"message":message}),
        "observed_at_ms",
        observed,
    )
}

fn dependency(readiness: &Value, now: i64) -> Option<Value> {
    let blocker = readiness["blockers"].as_array()?.iter().find(|blocker| {
        blocker["satisfied"] == false
            && blocker["task_state"]
                .as_str()
                .is_none_or(|state| matches!(state, "active" | "draft" | "canceled"))
    })?;
    let mut fact = observation(
        "task_dependency",
        "project_owner",
        "An outstanding task dependency blocks progress.",
        Some(now),
    );
    fact["dependency_task_id"] = json!(id(&blocker["id"])?);
    Some(fact)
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

fn workspace_approval(
    reasons: &[Value],
    attempt: Option<Uuid>,
    report: Option<Uuid>,
) -> Option<Value> {
    let gate = reasons.iter().find(|reason| {
        reason["code"] == "workspace_expansion_approval_pending"
            || (reason["code"] == "workspace_integrated_checks_required"
                && id(&reason["attempt_id"]) == attempt
                && report.is_some()
                && id(&reason["result_id"]) == report)
    })?;
    let owner = if gate["code"] == "workspace_expansion_approval_pending" {
        "project_owner"
    } else {
        "installation_owner"
    };
    Some(observation(
        "owner_approval",
        owner,
        "An owner decision is required to continue.",
        None,
    ))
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

fn recovery(row: &PgRow, retry: Option<&Value>, now: i64) -> Option<Value> {
    if let Some(at) = positive(row.get("recovery_started_at_ms"))
        && let Some(expiry) = positive(row.get("recovery_deadline_ms"))
    {
        let mut fact = observation(
            "recovery_running",
            "aq_worker",
            "The replacement attempt is running.",
            Some(at),
        );
        fact["recovery_session_id"] = json!(row.get::<Uuid, _>("session_id"));
        if now < at || now >= expiry {
            fact["freshness"] = json!("stale");
        }
        return Some(with_time(fact, "valid_until_ms", Some(expiry)));
    }

    if let Some(at) = positive(row.get("stalled_at_ms")) {
        let mut fact = observation(
            "recovery_stalled",
            "project_owner",
            "Recovery has stopped and needs intervention.",
            Some(at),
        );
        fact["next_retry_at_ms"] = Value::Null;
        return Some(fact);
    }

    let next = retry?["next_check_at_ms"]
        .as_i64()
        .filter(|next| *next > now)?;
    let session = row.get::<Option<Uuid>, _>("retry_session_id")?;
    let mut fact = observation(
        "recovery_retry_scheduled",
        "aq_scheduler",
        "AQ will retry after the recorded launch backoff.",
        row.get("retry_at_ms"),
    );
    fact["next_retry_at_ms"] = json!(next);
    fact["recovery_session_id"] = json!(session);
    Some(fact)
}

fn result_wait(row: &PgRow, readiness: &Value, reasons: &[Value], now: i64) -> Option<Value> {
    if !row.get::<bool, _>("stopped") {
        return None;
    }
    let Some(result) = row.get::<Option<Uuid>, _>("report_id") else {
        let attempt = row.get::<Uuid, _>("attempt_id");
        let next_check = reasons
            .iter()
            .find(|reason| {
                reason["code"] == "owner_retry_pending"
                    && id(&reason["attempt_id"]) == Some(attempt)
            })
            .and_then(|reason| reason["next_check_at_ms"].as_i64());
        return Some(with_time(
            observation(
                "result_capture",
                "aq_worker",
                "Implementation stopped and its result is awaiting capture.",
                row.get("finished_at_ms"),
            ),
            "next_check_at_ms",
            next_check,
        ));
    };
    let recorded_at: Option<i64> = row.get("result_at_ms");
    if !row.get::<bool, _>("delivery_outstanding")
        || readiness["complete"] != true
        || readiness.get("hierarchy").is_some()
        || !readiness["blockers"]
            .as_array()?
            .iter()
            .all(|blocker| blocker["satisfied"] == true)
    {
        return None;
    }
    let result_id = json!(result);
    let delivery_only = reasons.iter().all(|reason| {
        reason["code"] == "attempt_stopped_not_released"
            || (reason["result_id"] == result_id
                && matches!(
                    reason["code"].as_str(),
                    Some("result_ready" | "delivery_settlement_pending")
                ))
    });
    if !delivery_only || recorded_at.is_some_and(|at| at > now) {
        return None;
    }
    let mut fact = observation(
        "delivery_pending",
        "aq_delivery",
        "A successful result is recorded and awaits delivery.",
        recorded_at,
    );
    fact["successful_result_id"] = result_id;
    Some(fact)
}
