//! Explicit cross-project edits use Graph's dependency endpoint and the action journal.
use super::*;
use aq_human_work::cross_project::{self as cross, Edit, Receipt};

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Add {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
    pub blocker_project_id: Uuid,
    pub blocker_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub why: Option<String>,
    /// Replace a resumable limit hold with a wait on the blocker.
    #[serde(default)]
    pub resume_held: bool,
}
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Remove {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
    pub edge_id: Uuid,
}
impl GraphPayload for Add {
    common!(
        "task.dependency.cross_project.add",
        "task",
        aq_agent_grants::op::TASK_EDIT
    );
    fn valid(&self) -> bool {
        !self.blocker_id.is_nil()
            && !self.blocker_project_id.is_nil()
            && self.blocker_project_id != self.project_id
            && aq_human_work::dependency::valid(self.why.as_deref())
    }
    fn cross_dependency(&self) -> Option<Edit> {
        Some(Edit::Add {
            operation_id: self.operation_id,
            expected_version: self.expected_version.clone(),
            blocker_project_id: self.blocker_project_id,
            blocker_id: self.blocker_id,
            why: self.why.clone(),
        })
    }
    fn resume_held(&self) -> Option<Uuid> {
        self.resume_held.then_some(self.blocker_id)
    }
    fn operations(&self, _: &Current<'_>) -> ApiResult<Vec<Value>> {
        Err(ApiError::invalid())
    }
}
impl GraphPayload for Remove {
    common!(
        "task.dependency.cross_project.remove",
        "task",
        aq_agent_grants::op::TASK_EDIT
    );
    fn valid(&self) -> bool {
        !self.edge_id.is_nil()
    }
    fn cross_dependency(&self) -> Option<Edit> {
        Some(Edit::Remove {
            operation_id: self.operation_id,
            expected_version: self.expected_version.clone(),
            edge_id: self.edge_id,
        })
    }
    fn operations(&self, _: &Current<'_>) -> ApiResult<Vec<Value>> {
        Err(ApiError::invalid())
    }
}
pub(super) fn register(state: &AppState, r: &mut Registry) {
    r.register(GraphAction::<Add>::new(state))
        .expect("cross-project add adapter");
    r.register(GraphAction::<Remove>::new(state))
        .expect("cross-project remove adapter");
}
pub(super) fn schemas(r: &mut Registry) {
    r.register_schema::<GraphAction<Add>>()
        .expect("cross-project add schema");
    r.register_schema::<GraphAction<Remove>>()
        .expect("cross-project remove schema");
}
fn mapped(error: cross::Error) -> AppError {
    match error {
        cross::Error::Invalid => invalid(),
        cross::Error::Missing => AppError::NotFound(error.to_string()),
        cross::Error::Conflict
        | cross::Error::AttemptHoldsTask(_)
        | cross::Error::Busy
        | cross::Error::ProjectDisabled(_) => AppError::Conflict(error.to_string()),
        cross::Error::Unavailable => unavailable(),
    }
}

/// A typed refusal naming what blocks the edit and, when one exists, the command that settles it.
fn refusal(error: cross::Error, blocker: Option<(Uuid, Uuid)>) -> Result<Outcome> {
    Ok(match (error, blocker) {
        // A running attempt holds the task: stopping it settles the refusal.
        (cross::Error::AttemptHoldsTask(attempt), _) => Outcome::refused("task_held_by_attempt")
            .blocked_by(
                vec![existing::entity("execution_attempt", attempt, None)],
                Some("attempt.cancel"),
            ),
        (cross::Error::Missing, Some((project, task))) => Outcome::refused("blocker_not_visible")
            .blocked_by(
                vec![
                    existing::entity("project", project, None),
                    existing::entity("task", task, None),
                ],
                None,
            ),
        // Another edit holds the task lock; resubmitting with a new operation may succeed.
        (cross::Error::Busy, _) => Outcome::refused("busy"),
        (cross::Error::ProjectDisabled(project), _) => Outcome::refused("project_disabled")
            .blocked_by(vec![existing::entity("project", project, None)], None),
        (error, _) => return Err(mapped(error)),
    })
}

pub(super) fn valid_intent(raw: &Value, id: Uuid) -> bool {
    let Ok(request) = serde_json::from_value::<ActionRequest>(raw["request"].clone()) else {
        return false;
    };
    request.operation_id == id
        && raw["dependency"]["operation_id"] == json!(id)
        && raw["dependency"]["expected_version"].as_u64().is_some()
        && raw["dependency"]["task_id"] == request.subject.id
}

pub(super) async fn execute(
    state: &AppState,
    user: &User,
    request: &ActionRequest,
    record: &ProjectRecord,
    task: Uuid,
    edit: Edit,
    resume: Option<Uuid>,
) -> Result<Outcome> {
    let graph = runtime(state)?;
    let workspace = record.binding.graph_workspace_id;
    let subject = current(graph, workspace, task, "task").await?;
    if subject["metadata"]["aq:project_id"] != json!(record.binding.project_id) {
        return Err(invalid());
    }
    let mut tx = state.store.pool.begin().await.map_err(|_| unavailable())?;
    let project = record.binding.project_id;
    let scope = cross::bindings(&mut tx, &[project])
        .await
        .map_err(mapped)?
        .remove(&project)
        .ok_or_else(invalid)?;
    if scope.workspace != workspace {
        return Err(invalid());
    }
    let blocker = match &edit {
        Edit::Add {
            blocker_project_id,
            blocker_id,
            ..
        } => Some((*blocker_project_id, *blocker_id)),
        Edit::Remove { .. } => None,
    };
    let dependency = match edit
        .body_for_resume(&mut tx, &scope, project, task, resume.is_some())
        .await
    {
        Ok(body) => body,
        Err(error) => return refusal(error, blocker),
    };
    let bytes = serde_json::to_vec(
        &json!({"idempotency_key":format!("aq-dashboard-action:{}",request.operation_id),
        "dependency":dependency,"request":request}),
    )
    .map_err(|_| invalid())?;
    let send = async {
        let service = crate::agent_access::settlement_service_identity(graph, workspace)?;
        journal::Admission {
            id: request.operation_id,
            record,
            service: &service,
            body: &bytes,
            recovery: None,
            finding: None,
            workspace: &[],
            #[cfg(feature = "project_environments")]
            needs_task: None,
        }
        .retain(state, user)
        .await?;
        post(graph, workspace, &dependency, false).await
    };
    let outcome = if let Some(blocker) = resume {
        super::super::task_execution::resume_held(
            (state, user, request),
            (record, workspace, task, blocker),
            send,
        )
        .await?
    } else {
        send.await?
    };
    retain_why(&mut tx, &outcome, edit.why()).await?;
    tx.commit().await.map_err(|_| unavailable())?;
    Ok(outcome)
}

async fn retain_why(
    tx: &mut sqlx::PgConnection,
    outcome: &Outcome,
    why: Option<&str>,
) -> Result<()> {
    if outcome.disposition == Disposition::Confirmed
        && let Some(why) = why
    {
        let edge = outcome
            .affected_entities
            .iter()
            .find(|entity| entity.entity_type == "graph_edge")
            .and_then(|entity| entity.id.parse().ok())
            .ok_or_else(unavailable)?;
        Edit::retain_why(tx, edge, why).await.map_err(mapped)?;
    }
    Ok(())
}

async fn post(graph: &Runtime, workspace: Uuid, body: &Value, replay: bool) -> Result<Outcome> {
    let url = graph
        .url
        .join(&format!(
            "/v1/workspaces/{workspace}/cross-project-dependencies"
        ))
        .map_err(|_| unavailable())?;
    let response = aq_human_http::graph::read(
        graph
            .client
            .post(url)
            .bearer_auth(&graph.token)
            .header(
                "X-AQ-Graph-Expected-Actor",
                graph.mutation_actor.as_deref().ok_or_else(unavailable)?,
            )
            .json(body),
        524_288,
    )
    .await;
    Ok(match response {
        Ok(raw) => {
            let receipt = serde_json::from_slice::<Receipt>(&raw)
                .ok()
                .and_then(|r| r.response().ok());
            match receipt {
                Some(r) => Outcome::confirmed(
                    vec![],
                    vec![
                        existing::entity(
                            "graph_edge",
                            r["edge_id"].as_str().unwrap_or_default(),
                            None,
                        ),
                        existing::entity(
                            "task",
                            body["task_id"].as_str().unwrap_or_default(),
                            r["version"].as_str().map(str::to_owned),
                        ),
                    ],
                ),
                None => Outcome::unknown(),
            }
        }
        Err(aq_human_http::Error::Status(409)) if !replay => {
            let task = body["task_id"]
                .as_str()
                .and_then(|id| id.parse().ok())
                .ok_or_else(unavailable)?;
            match current(graph, workspace, task, "task").await {
                Ok(node) if node["version"] != body["expected_version"] => node["version"]
                    .as_u64()
                    .map_or_else(Outcome::unknown, |v| stale("task", v)),
                Ok(_) => Outcome::refused("graph_rejected"),
                Err(_) => Outcome::unknown(),
            }
        }
        Err(aq_human_http::Error::Status(400 | 403 | 404 | 422)) if !replay => {
            Outcome::refused("graph_rejected")
        }
        _ => Outcome::unknown(),
    })
}

pub(super) async fn reconcile(
    state: &AppState,
    user: &User,
    record: &ProjectRecord,
    graph: &Runtime,
    intent: journal::Intent,
) -> Result<Outcome> {
    let raw: Value = serde_json::from_slice(&intent.body).map_err(|_| unavailable())?;
    let request: ActionRequest =
        serde_json::from_value(raw["request"].clone()).map_err(|_| unavailable())?;
    let send = post(graph, intent.workspace, &raw["dependency"], true);
    let outcome = if request.payload["resume_held"] == true {
        let task = request.subject.id.parse().map_err(|_| unavailable())?;
        let blocker = request.payload["blocker_id"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .ok_or_else(unavailable)?;
        super::super::task_execution::resume_held(
            (state, user, &request),
            (record, intent.workspace, task, blocker),
            send,
        )
        .await?
    } else {
        send.await?
    };
    if request.kind == "task.dependency.cross_project.add" {
        let mut conn = state
            .store
            .pool
            .acquire()
            .await
            .map_err(|_| unavailable())?;
        retain_why(
            &mut conn,
            &outcome,
            Some(aq_human_work::dependency::stated(
                request.payload["why"].as_str(),
            )),
        )
        .await?;
    }
    Ok(outcome)
}
