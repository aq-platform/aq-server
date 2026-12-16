//! Pure projections of recorded task hold evidence. Authorization and
//! forge URL validation remain at the server boundary.
use serde_json::{Value, json};
use sqlx::{Row, postgres::PgRow};
use uuid::Uuid;

pub fn id(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
}

pub fn positive(value: Option<i64>) -> Option<i64> {
    value.filter(|value| *value > 0)
}

pub fn with_time(mut fact: Value, key: &str, time: Option<i64>) -> Value {
    if let Some(time) = positive(time) {
        fact[key] = json!(time);
    }
    fact
}

pub fn observation(code: &str, owner: &str, message: &str, observed: Option<i64>) -> Value {
    with_time(
        json!({"code":code,"freshness":"current","blocker_owner":owner,"message":message}),
        "observed_at_ms",
        observed,
    )
}

pub fn dependency(readiness: &Value, now: i64) -> Option<Value> {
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

pub fn workspace_approval(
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

pub fn recovery(row: &PgRow, retry: Option<&Value>, now: i64) -> Option<Value> {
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

pub fn result_wait(row: &PgRow, readiness: &Value, reasons: &[Value], now: i64) -> Option<Value> {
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
        || readiness["blocker_counts"]["unsatisfied"]
            .as_str()
            .is_some_and(|n| n != "0")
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
