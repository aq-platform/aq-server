//! Task callers select a source; execution retains the live playbook authority.
use super::driver::Driver;
use crate::admission::RequestDeadline;
use crate::{AppState, agent_access::grant_check, error::AppError};
use aq_agent_grants::{Decision, Refusal};
use axum::{
    Extension, Json, Router,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

type Result<T> = std::result::Result<T, AppError>;
fn unavailable(_: impl std::fmt::Debug) -> AppError {
    AppError::Busy
}
fn missing() -> AppError {
    AppError::NotFound("No such playbook run in this project".into())
}
fn invalid(message: &str) -> AppError {
    AppError::BadRequest(message.into())
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/agent/playbooks/start", post(start))
        .route("/v1/agent/playbooks/show", post(show))
        .route("/v1/agent/playbooks/wait", post(wait))
}

async fn caller(
    state: &AppState,
    headers: &HeaderMap,
    name: &str,
) -> std::result::Result<grant_check::AgentCaller, Response> {
    let request = Uuid::new_v4();
    let agent = grant_check::agent_caller(state, headers)
        .await
        .map_err(|code| {
            crate::commands::refuse(
                Refusal::error(code, name, "Authenticate as a task agent"),
                request,
            )
        })?;
    let spec = crate::commands::registry()
        .get(name)
        .expect("registered playbook command");
    let (decision, target) = agent.authorize(state, spec, &mut Default::default()).await;
    let checked =
        aq_agent_grants::GrantRequest::new(spec.name, spec.grant.expect("playbook grant"), target);
    let audit = aq_agent_grants::AuditEntry::agent(agent.ids, checked, &decision, request);
    if grant_check::DISPATCHED.try_with(|_| ()).is_err() {
        grant_check::audit(state, &audit).await;
    }
    if let Decision::Deny(refusal) = decision {
        return Err(crate::commands::refuse(refusal, request));
    }
    Ok(agent)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    playbook_id: String,
    entry: Option<String>,
    #[serde(default)]
    input: Value,
    operation_id: Option<Uuid>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Show {
    run_id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wait {
    run_id: String,
    timeout_ms: u64,
}

async fn start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Start>,
) -> Response {
    let agent = match caller(&state, &headers, "playbook.run.start").await {
        Ok(a) => a,
        Err(r) => return r,
    };
    async {
        let driver = state
            .internal_work
            .authoring()
            .driver()
            .map_err(unavailable)?;
        start_run(&driver, agent.ids.project_id, agent.ids.task_id, body)
            .await
            .map(Json)
    }
    .await
    .into_response()
}

async fn start_run(driver: &Driver, project: Uuid, task: Uuid, body: Start) -> Result<Value> {
    let source = driver
        .manual_source(project, &body.playbook_id)
        .await
        .map_err(|error| match error {
            super::domain::Error::Forbidden => missing(),
            other => unavailable(other),
        })?
        .ok_or_else(missing)?;
    let entry = manual_entry(
        &source.artifact.content.playbook.entries,
        body.entry.as_deref(),
    )?;
    let depth = next_depth(driver, task).await?;
    let operation = body.operation_id.unwrap_or_else(Uuid::new_v4);
    // Task-bound request IDs cannot replay another task's admission.
    let request_id = super::domain::stable_id(
        "aq.playbook.task.admission",
        task,
        1,
        &operation.to_string(),
    )
    .map_err(unavailable)?;
    let admitted = driver
        .admit_manual(
            project,
            source,
            request_id,
            entry,
            body.input,
            Some((task, depth)),
        )
        .await
        .map_err(|error| match error {
            super::domain::Error::Invalid => {
                invalid("The input does not match this playbook entry")
            }
            other => unavailable(other),
        })?;
    let receipt = admitted.receipt.ok_or(AppError::Busy)?;
    Ok(json!({"run_id":receipt.run_id,"started_by_task":task}))
}

fn manual_entry<T>(
    entries: &std::collections::BTreeMap<String, T>,
    requested: Option<&str>,
) -> Result<String> {
    if entries.is_empty() {
        return Err(invalid(
            "This playbook has no entry that can be started by hand",
        ));
    }
    if let Some(entry) = requested {
        return entries
            .contains_key(entry)
            .then(|| entry.to_owned())
            .ok_or_else(|| invalid("This playbook has no manual entry with that name"));
    }
    if entries.contains_key("main") {
        return Ok("main".into());
    }
    if entries.len() == 1 {
        return Ok(entries.keys().next().unwrap().clone());
    }
    Err(invalid("Choose a manual entry with entry"))
}

async fn next_depth(driver: &Driver, task: Uuid) -> Result<i64> {
    let service = &driver.service;
    let limit: Option<Value> = sqlx::query_scalar(
        "SELECT value FROM scoped_playbook_settings WHERE key='global.playbooks.max_run_depth'",
    )
    .fetch_optional(&service.pool)
    .await
    .map_err(unavailable)?;
    let limit = limit
        .unwrap_or(json!(3))
        .as_i64()
        .filter(|n| *n >= 0)
        .ok_or(AppError::Internal)?;
    // work.ensure retains both the task and the engine intent that created it.
    let parent: Option<String> = sqlx::query_scalar(
        "SELECT e.run_id FROM playbook_effects e LEFT JOIN playbook_host_operations h USING(namespace_id,generation,intent_id) WHERE e.namespace_id=$1 AND e.generation=$2 AND e.command_name='work.ensure' AND (h.subject_id=$3 OR e.receipt#>>'{subject,id}'=$3 OR e.receipt->>'task'=$3) ORDER BY e.created_at_ms,e.operation_id LIMIT 1")
        .bind(service.namespace.namespace_id).bind(service.namespace.generation).bind(task.to_string())
        .fetch_optional(&service.pool).await.map_err(unavailable)?;
    let mut depth = 0;
    if let Some(parent) = parent {
        let page = driver.inspect_run(parent).await.map_err(unavailable)?;
        let root = page["items"][0]["root"]
            .as_str()
            .ok_or(AppError::Internal)?;
        depth = sqlx::query_scalar::<_, i64>("SELECT run_depth FROM playbook_admissions WHERE namespace_id=$1 AND generation=$2 AND receipt->>'run_id'=$3")
            .bind(service.namespace.namespace_id).bind(service.namespace.generation).bind(root)
            .fetch_optional(&service.pool).await.map_err(unavailable)?.unwrap_or(0);
    }
    checked_depth(depth, limit)
}
fn checked_depth(parent: i64, limit: i64) -> Result<i64> {
    parent
        .checked_add(1)
        .filter(|depth| *depth <= limit)
        .ok_or_else(|| invalid("Run refused by Setting global.playbooks.max_run_depth"))
}

async fn show(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Show>,
) -> Response {
    let agent = match caller(&state, &headers, "playbook.run.show").await {
        Ok(a) => a,
        Err(r) => return r,
    };
    async {
        let driver = state
            .internal_work
            .authoring()
            .driver()
            .map_err(unavailable)?;
        read_run(&driver, agent.ids.project_id, &body.run_id)
            .await
            .map(Json)
    }
    .await
    .into_response()
}
async fn wait(
    State(state): State<AppState>,
    deadline: Option<Extension<RequestDeadline>>,
    headers: HeaderMap,
    Json(body): Json<Wait>,
) -> Response {
    let agent = match caller(&state, &headers, "playbook.run.wait").await {
        Ok(a) => a,
        Err(r) => return r,
    };
    async {
        let driver = state
            .internal_work
            .authoring()
            .driver()
            .map_err(unavailable)?;
        let applied = applied_wait_ms(
            body.timeout_ms,
            deadline.map(|Extension(d)| d.0),
            tokio::time::Instant::now(),
        );
        wait_run(
            &driver,
            agent.ids.project_id,
            &body.run_id,
            body.timeout_ms,
            applied,
        )
        .await
        .map(Json)
    }
    .await
    .into_response()
}
async fn read_run(driver: &Driver, project: Uuid, run: &str) -> Result<Value> {
    let page = driver.inspect_run(run.into()).await.map_err(unavailable)?;
    let item = page["items"]
        .as_array()
        .and_then(|items| items.first())
        .ok_or_else(missing)?;
    let root = item["root"].as_str().ok_or(AppError::Internal)?;
    if driver
        .service
        .run_project(root)
        .await
        .map_err(unavailable)?
        != project
    {
        return Err(missing());
    }
    let task: Option<Uuid> = sqlx::query_scalar::<_, Option<Uuid>>("SELECT started_by_task FROM playbook_admissions WHERE namespace_id=$1 AND generation=$2 AND receipt->>'run_id'=$3")
        .bind(driver.service.namespace.namespace_id).bind(driver.service.namespace.generation).bind(root)
        .fetch_optional(&driver.service.pool).await.map_err(unavailable)?.flatten();
    let mut answer = json!({"run_id":run,"status":item["status"],"outcome":item["outcome"],"output":item["output"],"started_by_task":task});
    if without_verdict(&answer) || refused(&answer) {
        let cause = driver.run_cause(run).await.map_err(unavailable)?;
        answer["cause"] = serde_json::to_value(cause).map_err(|_| AppError::Internal)?;
    }
    Ok(answer)
}
/// A finished run that gave no verdict: it failed, was cancelled, or took
/// the playbook's own `failed` outcome (a command's `on_error`). Its answer
/// carries `cause`, the typed cause of the last command it could not
/// complete (task 8b2822d4), null when none is recorded. A `checks` run
/// whose `work.read` timed out used to answer only `failed` and no output.
fn without_verdict(value: &Value) -> bool {
    terminal(value)
        && (value["status"] != "completed"
            || value["outcome"].is_null()
            || value["outcome"] == "failed")
}
/// A finished run whose verdict is a refusal (`checks`: `refused`, or
/// `closed` when a wait was refused): its answer also carries `cause`, the
/// code, detail and next action of the command the host refused (task
/// 76596966), null when none is recorded. A check run refused for a retained
/// result used to answer only `outcome: refused`.
fn refused(value: &Value) -> bool {
    terminal(value) && matches!(value["outcome"].as_str(), Some("refused" | "closed"))
}
fn terminal(value: &Value) -> bool {
    matches!(
        value["status"].as_str(),
        Some("completed" | "failed" | "cancelled")
    )
}
async fn wait_run(
    driver: &Arc<Driver>,
    project: Uuid,
    run: &str,
    requested_ms: u64,
    applied_ms: u64,
) -> Result<Value> {
    wait_observation(requested_ms, applied_ms, || read_run(driver, project, run)).await
}

/// The longest wait one `/v1/agent/playbooks/wait` request serves. A longer
/// `timeout_ms` is capped to it, and to [`DEADLINE_MARGIN`] before the
/// request's admission deadline (15 s for this route), so the answer is a
/// normal "still running" observation instead of a 503 "request deadline
/// exceeded". The caller waits again; `aq playbook run wait` does so itself.
pub(crate) const MAX_WAIT_MS: u64 = 10_000;
/// Time kept for the last observation and the response before the deadline.
const DEADLINE_MARGIN: Duration = Duration::from_secs(2);

/// The wait this request serves: the requested one, capped to
/// [`MAX_WAIT_MS`] and to the margin before the admission deadline.
fn applied_wait_ms(
    requested_ms: u64,
    deadline: Option<tokio::time::Instant>,
    now: tokio::time::Instant,
) -> u64 {
    let capped = requested_ms.min(MAX_WAIT_MS);
    let Some(deadline) = deadline else {
        return capped;
    };
    let left = deadline
        .saturating_duration_since(now)
        .saturating_sub(DEADLINE_MARGIN);
    capped.min(u64::try_from(left.as_millis()).unwrap_or(u64::MAX))
}

/// A run that has not finished within the applied wait. `status` stays
/// `running` for existing callers; `run_status` is the last observed engine
/// status (null when no observation finished in time).
fn still_running(observed: Option<&Value>, requested_ms: u64, applied_ms: u64) -> Value {
    json!({
        "status":"running","outcome":null,"output":null,
        "run_status": observed.map_or(Value::Null, |v| v["status"].clone()),
        "requested_timeout_ms": requested_ms,
        "applied_timeout_ms": applied_ms,
        "capped": applied_ms < requested_ms,
    })
}

async fn wait_observation<F, Fut>(requested_ms: u64, applied_ms: u64, mut read: F) -> Result<Value>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let deadline = tokio::time::Instant::now()
        .checked_add(Duration::from_millis(applied_ms))
        .ok_or_else(|| invalid("timeout_ms is out of range"))?;
    // A zero wait is one observation. Positive waits also bound the first read.
    let mut value = if applied_ms == 0 {
        read().await?
    } else {
        match tokio::time::timeout_at(deadline, read()).await {
            Ok(result) => result?,
            Err(_) => return Ok(still_running(None, requested_ms, applied_ms)),
        }
    };
    loop {
        if terminal(&value) {
            return Ok(value);
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        let next = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            read().await
        };
        match tokio::time::timeout_at(deadline, next).await {
            Ok(result) => value = result?,
            Err(_) => break,
        }
    }
    Ok(still_running(Some(&value), requested_ms, applied_ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn only_a_finished_run_without_a_verdict_carries_a_cause() {
        let run = |status: &str, outcome: Value| json!({"status": status, "outcome": outcome});
        assert!(without_verdict(&run("completed", json!("failed"))));
        assert!(without_verdict(&run("completed", Value::Null)));
        assert!(without_verdict(&run("failed", Value::Null)));
        assert!(without_verdict(&run("cancelled", Value::Null)));
        assert!(!without_verdict(&run("completed", json!("passed"))));
        assert!(!without_verdict(&run("completed", json!("checks_failed"))));
        assert!(!without_verdict(&run("waiting", Value::Null)));
        // Task 76596966: a refused check run names its refusal too.
        assert!(refused(&run("completed", json!("refused"))));
        assert!(refused(&run("completed", json!("closed"))));
        assert!(!refused(&run("completed", json!("passed"))));
        assert!(!refused(&run("waiting", json!("refused"))));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_returns_terminal_output_or_running_at_deadline() {
        let finished = json!({"status":"completed","outcome":"ok","output":{"answer":42}});
        assert_eq!(
            wait_observation(0, 0, || std::future::ready(Ok(finished.clone())))
                .await
                .unwrap(),
            finished
        );
        let answer = wait_observation(1, 1, || async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok(finished.clone())
        })
        .await
        .unwrap();
        assert_eq!(answer, still_running(None, 1, 1));
        assert_eq!(answer["run_status"], Value::Null);
        let answer = wait_observation(500, 500, || {
            std::future::ready(Ok(json!({"status":"waiting"})))
        })
        .await
        .unwrap();
        assert_eq!(
            answer,
            json!({"status":"running","outcome":null,"output":null,"run_status":"waiting",
                "requested_timeout_ms":500,"applied_timeout_ms":500,"capped":false})
        );
        assert!(
            wait_observation(0, 0, || std::future::ready(Err(missing())))
                .await
                .is_err()
        );
    }

    /// A run that finishes before the cap answers its result unchanged.
    #[tokio::test(start_paused = true)]
    async fn wait_that_finishes_before_the_cap_returns_the_result() {
        let finished = json!({"status":"completed","outcome":"ok","output":{"answer":42}});
        let started = tokio::time::Instant::now();
        let mut observations = 0;
        let answer = wait_observation(600_000, MAX_WAIT_MS, || {
            observations += 1;
            std::future::ready(Ok(if observations < 4 {
                json!({"status":"waiting"})
            } else {
                finished.clone()
            }))
        })
        .await
        .unwrap();
        assert_eq!(answer, finished);
        assert_eq!(started.elapsed(), Duration::from_millis(300));
    }

    /// A requested wait longer than the cap ends at the cap with the observed
    /// run state and the applied wait, not past the request deadline.
    #[tokio::test(start_paused = true)]
    async fn wait_longer_than_the_cap_answers_running_at_the_cap() {
        let started = tokio::time::Instant::now();
        let answer = wait_observation(600_000, MAX_WAIT_MS, || {
            std::future::ready(Ok(json!({"status":"blocked"})))
        })
        .await
        .unwrap();
        assert_eq!(started.elapsed(), Duration::from_millis(MAX_WAIT_MS));
        assert_eq!(answer["status"], "running");
        assert_eq!(answer["run_status"], "blocked");
        assert_eq!(answer["requested_timeout_ms"], 600_000);
        assert_eq!(answer["applied_timeout_ms"], MAX_WAIT_MS);
        assert_eq!(answer["capped"], true);
    }

    #[test]
    fn applied_wait_is_capped_below_the_request_deadline() {
        let now = tokio::time::Instant::now();
        // Without a gate deadline, only the fixed cap applies.
        assert_eq!(applied_wait_ms(500, None, now), 500);
        assert_eq!(applied_wait_ms(600_000, None, now), MAX_WAIT_MS);
        // The general lane's 15 s deadline leaves the full cap.
        let general = Some(now + Duration::from_secs(15));
        assert_eq!(applied_wait_ms(600_000, general, now), MAX_WAIT_MS);
        assert_eq!(applied_wait_ms(0, general, now), 0);
        // A deadline-sized request: 15 s requested, 15 s deadline.
        assert_eq!(applied_wait_ms(15_000, general, now), MAX_WAIT_MS);
        // Time already spent (queue, authentication) shortens the wait.
        let late = Some(now + Duration::from_secs(5));
        assert_eq!(applied_wait_ms(600_000, late, now), 3_000);
        // At or past the margin, the wait is one immediate observation.
        assert_eq!(
            applied_wait_ms(600_000, Some(now + Duration::from_secs(1)), now),
            0
        );
        assert_eq!(applied_wait_ms(600_000, Some(now), now), 0);
    }

    /// A deadline-sized wait through the admission gate: the uncapped wait
    /// overruns the general lane's 15 s deadline and is refused with 503; the
    /// capped wait answers 200 "running" before it.
    #[tokio::test(start_paused = true)]
    async fn deadline_sized_wait_through_the_gate_answers_before_the_deadline() {
        use axum::{body::Body, http::Request, http::StatusCode, middleware::from_fn_with_state};
        use tower::ServiceExt;
        let admission = Arc::new(crate::admission::Admission::new(&Default::default()));
        let route = |capped: bool| {
            post(
                move |deadline: Option<Extension<RequestDeadline>>, Json(body): Json<Wait>| async move {
                    let applied = if capped {
                        applied_wait_ms(
                            body.timeout_ms,
                            deadline.map(|Extension(d)| d.0),
                            tokio::time::Instant::now(),
                        )
                    } else {
                        body.timeout_ms
                    };
                    wait_observation(body.timeout_ms, applied, || {
                        std::future::ready(Ok(json!({"status":"waiting"})))
                    })
                    .await
                    .map(Json)
                    .into_response()
                },
            )
        };
        // Uncapped, a wait past the 15 s deadline is refused; capped, a
        // deadline-sized 15 s wait answers at the cap.
        for (capped, requested) in [(false, 20_000), (true, 15_000)] {
            let router = Router::new()
                .route("/v1/agent/playbooks/wait", route(capped))
                .layer(from_fn_with_state(
                    admission.clone(),
                    crate::admission::gate,
                ));
            let request = Request::post("/v1/agent/playbooks/wait")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"run_id":"run-1","timeout_ms":requested}).to_string(),
                ))
                .unwrap();
            let started = tokio::time::Instant::now();
            let response = router.oneshot(request).await.unwrap();
            if !capped {
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(started.elapsed(), Duration::from_secs(15));
                continue;
            }
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(started.elapsed(), Duration::from_millis(MAX_WAIT_MS));
            let body = axum::body::to_bytes(response.into_body(), 1 << 16)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                body,
                json!({"status":"running","outcome":null,"output":null,"run_status":"waiting",
                    "requested_timeout_ms":15_000,"applied_timeout_ms":MAX_WAIT_MS,"capped":true})
            );
        }
    }

    #[test]
    fn manual_entry_selection_and_refusals() {
        let mut entries = BTreeMap::new();
        let error = manual_entry::<()>(&entries, None).unwrap_err();
        assert!(format!("{error:?}").contains("no entry that can be started by hand"));
        entries.insert("review".into(), ());
        assert_eq!(manual_entry(&entries, None).unwrap(), "review");
        assert!(manual_entry(&entries, Some("missing")).is_err());
        entries.insert("publish".into(), ());
        assert!(manual_entry(&entries, None).is_err());
        entries.insert("main".into(), ());
        assert_eq!(manual_entry(&entries, None).unwrap(), "main");
        assert_eq!(manual_entry(&entries, Some("review")).unwrap(), "review");
    }

    #[test]
    fn nesting_limit_names_setting_and_handles_boundary() {
        assert_eq!(checked_depth(0, 3).unwrap(), 1);
        assert_eq!(checked_depth(2, 3).unwrap(), 3);
        for (parent, limit) in [(3, 3), (0, 0), (i64::MAX, i64::MAX)] {
            assert!(
                format!("{:?}", checked_depth(parent, limit).unwrap_err())
                    .contains("global.playbooks.max_run_depth")
            );
        }
    }

    #[test]
    fn task_inputs_do_not_accept_project_or_provenance() {
        for field in ["project_id", "started_by_task", "run_depth", "grant_id"] {
            let mut start = json!({"playbook_id":"review"});
            start[field] = json!(Uuid::new_v4());
            assert!(serde_json::from_value::<Start>(start).is_err());
        }
        for status in ["completed", "failed", "cancelled"] {
            assert!(terminal(&json!({"status":status})));
        }
        for status in ["admitted", "waiting", "blocked", "finishing"] {
            assert!(!terminal(&json!({"status":status})));
        }
    }
}
