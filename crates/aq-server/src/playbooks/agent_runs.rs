//! Task callers select a source; execution retains the live playbook authority.
use super::{domain::grant_actor, driver::Driver, service::PrepareRequest};
use crate::{AppState, agent_access::grant_check, error::AppError};
use aq_agent_grants::{Decision, Refusal};
use axum::{
    Json, Router,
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
    let service = &driver.service;
    // Library ownership follows the root source, including for child playbooks.
    let source: Option<(String, Option<Uuid>)> = sqlx::query_as(
        "WITH RECURSIVE ancestry AS (
         SELECT id,binding,parent_source_id,project_id,deleted_at_ms,0 AS depth FROM playbook_sources WHERE id=$1 AND deleted_at_ms IS NULL
         UNION ALL SELECT p.id,p.binding,p.parent_source_id,p.project_id,p.deleted_at_ms,a.depth+1 FROM playbook_sources p JOIN ancestry a ON p.id=a.parent_source_id)
         SELECT (SELECT binding FROM ancestry WHERE depth=0),project_id FROM ancestry WHERE parent_source_id IS NULL AND deleted_at_ms IS NULL")
        .bind(&body.playbook_id).fetch_optional(&service.pool).await.map_err(unavailable)?;
    let (binding, owner) = source.ok_or_else(missing)?;
    if owner.is_some_and(|owner| owner != project) {
        return Err(missing());
    }
    let live = driver
        .binding_activation(binding.clone())
        .await
        .map_err(unavailable)?
        .ok_or_else(missing)?;
    let artifact = driver
        .installed_artifact(live.artifact)
        .await
        .map_err(unavailable)?
        .ok_or_else(missing)?;
    let entry = manual_entry(&artifact.content.playbook.entries, body.entry.as_deref())?;
    let depth = next_depth(driver, task).await?;
    let (grant_id, grant_revision) = grant_actor(&live.authority).map_err(unavailable)?;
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
        .admit_from_task(
            PrepareRequest {
                request_id,
                grant_id,
                grant_revision,
                binding,
                expected_activation_revision: live.revision,
                entry,
                input: body.input,
            },
            project,
            task,
            depth,
        )
        .await
        .map_err(unavailable)?;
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
        wait_run(&driver, agent.ids.project_id, &body.run_id, body.timeout_ms)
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
    Ok(
        json!({"run_id":run,"status":item["status"],"outcome":item["outcome"],"output":item["output"],"started_by_task":task}),
    )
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
    timeout_ms: u64,
) -> Result<Value> {
    wait_observation(timeout_ms, || read_run(driver, project, run)).await
}

async fn wait_observation<F, Fut>(timeout_ms: u64, mut read: F) -> Result<Value>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let deadline = tokio::time::Instant::now()
        .checked_add(Duration::from_millis(timeout_ms))
        .ok_or_else(|| invalid("timeout_ms is out of range"))?;
    // A zero wait is one observation. Positive waits also bound the first read.
    let mut value = if timeout_ms == 0 {
        read().await?
    } else {
        match tokio::time::timeout_at(deadline, read()).await {
            Ok(result) => result?,
            Err(_) => return Ok(json!({"status":"running","outcome":null,"output":null})),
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
    Ok(json!({"status":"running","outcome":null,"output":null}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[tokio::test(start_paused = true)]
    async fn wait_returns_terminal_output_or_running_at_deadline() {
        let finished = json!({"status":"completed","outcome":"ok","output":{"answer":42}});
        assert_eq!(
            wait_observation(0, || std::future::ready(Ok(finished.clone())))
                .await
                .unwrap(),
            finished
        );
        let answer = wait_observation(1, || async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok(finished.clone())
        })
        .await
        .unwrap();
        assert_eq!(answer["status"], "running");
        let mut observations = 0;
        let answer = wait_observation(1000, || {
            observations += 1;
            std::future::ready(Ok(if observations == 1 {
                json!({"status":"waiting"})
            } else {
                finished.clone()
            }))
        })
        .await
        .unwrap();
        assert_eq!(answer, finished);
        let answer = wait_observation(500, || std::future::ready(Ok(json!({"status":"waiting"}))))
            .await
            .unwrap();
        assert_eq!(
            answer,
            json!({"status":"running","outcome":null,"output":null})
        );
        assert!(
            wait_observation(0, || std::future::ready(Err(missing())))
                .await
                .is_err()
        );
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
