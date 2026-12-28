//! F1b credentials authorize only creation, with a session-private journal.
use super::super::graph_actions::{
    DependencyAdd, DependencyRemove, GraphAction, TaskEdit, TaskParentSet, TaskReprioritize,
    TaskRoleSet, TaskRouteClear, TaskRouteSet,
};
use super::*;
use crate::agent_access::supervisor_conversation::reply::{
    SupervisorPrincipal, authenticate_in_transaction,
};
use crate::dashboard_api::{
    actions::{self, ActionKind, ActionRequest, Outcome, Registry},
    contract::Scope,
    errors::ApiError,
};
use async_trait::async_trait;
use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use schemars::JsonSchema;

type ApiResult<T> = std::result::Result<T, ApiError>;

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
struct SingleGraph {
    graph: GraphCreate,
    workspace: Vec<aq_project_policy::workspace::Requirement>,
}
impl GraphPayload for SingleGraph {
    const KIND: &'static str = "task.create";
    const GRANT: &'static str = aq_agent_grants::op::TASK_CREATE_SUBTASK;
    const TARGET: aq_command_registry::TargetRule = aq_command_registry::TargetRule::ParentTask {
        field: "parent_id",
        unparented: aq_agent_grants::op::TASK_CREATE_PROJECT,
    };
    const ENTITY: &'static str = "project";
    const CREATES_WORKSPACE: bool = true;
    fn operation_id(&self) -> Uuid {
        self.graph.operation_id
    }
    fn project_id(&self) -> Uuid {
        self.graph.project_id
    }
    fn expected(&self) -> &str {
        &self.graph.expected_version
    }
    fn valid(&self) -> bool {
        self.graph.valid()
    }
    fn tasks(&self) -> Vec<Uuid> {
        self.graph.tasks()
    }
    fn roles(&self) -> Vec<&str> {
        self.graph.roles()
    }
    fn workspace_requirements(&self) -> &[aq_project_policy::workspace::Requirement] {
        &self.workspace
    }
    fn operations(&self, c: &Current<'_>) -> ApiResult<Vec<Value>> {
        self.graph.operations(c)
    }
}
struct Single(GraphAction<SingleGraph>);
fn single(request: &ActionRequest, p: &super::super::commands::Create) -> ApiResult<SingleGraph> {
    if !aq_project_policy::workspace::valid_list(&p.workspace) {
        return Err(ApiError::invalid());
    }
    let project = request
        .subject
        .id
        .parse()
        .map_err(|_| ApiError::invalid())?;
    Ok(SingleGraph {
        graph: GraphCreate {
            operation_id: p.operation_id,
            project_id: project,
            expected_version: p.expected_project_revision.clone(),
            tasks: vec![Task {
                id: p.operation_id,
                title: p.title.clone(),
                body: p.body.clone(),
                acceptance_criteria: p.acceptance_criteria.clone(),
                labels: p.labels.clone(),
                task_state: serde_json::from_value(json!(p.task_state))
                    .map_err(|_| ApiError::invalid())?,
                parent_id: p.parent_id,
                priority: p.priority,
                story_points: p.story_points,
                role: p.role.clone(),
                intelligence_hint: p.intelligence_hint.clone(),
                task_type: p.task_type.clone(),
                #[cfg(feature = "project_environments")]
                needs: p.needs.clone(),
            }],
            edges: vec![],
        },
        workspace: p.workspace.clone(),
    })
}
#[async_trait]
impl ActionKind for Single {
    type Payload = super::super::commands::Create;
    const KIND: &'static str = "task.create";
    const GRANT: &'static str = aq_agent_grants::op::TASK_CREATE_SUBTASK;
    const TARGET: aq_command_registry::TargetRule = aq_command_registry::TargetRule::ParentTask {
        field: "parent_id",
        unparented: aq_agent_grants::op::TASK_CREATE_PROJECT,
    };
    async fn authorize(
        &self,
        s: &AppState,
        u: &User,
        r: &ActionRequest,
        p: &Self::Payload,
    ) -> ApiResult<Scope> {
        self.0.authorize(s, u, r, &single(r, p)?).await
    }
    async fn authorize_lookup(
        &self,
        s: &AppState,
        u: &User,
        scope: &Scope,
        op: Option<&actions::Operation>,
    ) -> ApiResult<()> {
        self.0.authorize_lookup(s, u, scope, op).await
    }
    async fn execute(
        &self,
        s: &AppState,
        u: &User,
        r: &ActionRequest,
        p: Self::Payload,
    ) -> Outcome {
        match single(r, &p) {
            Ok(p) => self.0.execute(s, u, r, p).await,
            Err(_) => Outcome::unknown(),
        }
    }
    async fn reconcile(
        &self,
        s: &AppState,
        u: &User,
        op: &actions::Operation,
    ) -> ApiResult<Option<Outcome>> {
        self.0.reconcile(s, u, op).await
    }
}
fn registry(state: &AppState, p: SupervisorPrincipal) -> ApiResult<Registry> {
    let mut r = Registry::default();
    macro_rules! adapter {
        ($payload:ty) => {
            GraphAction::<$payload>::for_supervisor(state, p.clone())
        };
    }
    r.register(adapter!(GraphCreate))?;
    r.register(Single(adapter!(SingleGraph)))?;
    r.register(adapter!(TaskRoleSet))?;
    r.register(adapter!(TaskEdit))?;
    r.register(adapter!(TaskReprioritize))?;
    r.register(adapter!(TaskRouteSet))?;
    r.register(adapter!(TaskRouteClear))?;
    r.register(adapter!(super::super::graph_actions::cross_project::Add))?;
    r.register(adapter!(super::super::graph_actions::cross_project::Remove))?;
    r.register(adapter!(DependencyAdd))?;
    r.register(adapter!(DependencyRemove))?;
    r.register(adapter!(TaskParentSet))?;
    Ok(r)
}
pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/actions", post(create))
        .route("/api/v1/operations/{id}", get(lookup))
        .layer(axum::extract::DefaultBodyLimit::max(65536))
}
fn bearer(headers: &HeaderMap) -> ApiResult<&str> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(|| ApiError::for_status(StatusCode::UNAUTHORIZED))
}
async fn principal(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    headers: &HeaderMap,
) -> ApiResult<SupervisorPrincipal> {
    let p = authenticate_in_transaction(
        &state.store.pool,
        tx,
        bearer(headers)?,
        "enqueue",
        (state.clock)()
            .timestamp_millis()
            .try_into()
            .map_err(|_| ApiError::unavailable())?,
    )
    .await
    .map_err(ApiError::from)?;
    let collision: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id=$1)")
        .bind(p.session_id)
        .fetch_one(&mut **tx)
        .await?;
    if collision {
        return Err(ApiError::for_status(StatusCode::FORBIDDEN));
    }
    Ok(p)
}
fn journal_user(p: &SupervisorPrincipal) -> User {
    // This is only an opaque journal identity. No Owner adapter is installed.
    User {
        id: p.session_id,
        email: String::new(),
        role: crate::store::Role::Viewer,
        issuer: None,
        subject: None,
    }
}
async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    bytes: std::result::Result<Bytes, axum::extract::rejection::BytesRejection>,
) -> ApiResult<(StatusCode, Json<actions::OperationResponse>)> {
    let bytes = bytes.map_err(|e| ApiError::for_status(e.status()))?;
    let mut tx = state.store.pool.begin().await?;
    // Keep lifecycle and credential locks through protected admission/dispatch.
    let p = principal(&state, &mut tx, &headers).await?;
    let user = journal_user(&p);
    let request: ActionRequest = serde_json::from_value(
        crate::agent_access::scheduling::parse::parse(&bytes).map_err(|_| ApiError::invalid())?,
    )
    .map_err(|_| ApiError::invalid())?;
    let op = registry(&state, p)?
        .for_user(&state, &user)
        .submit_scoped(request, None)
        .await?;
    let response = actions::response(&state, actions::with_delivery(&state, op).await);
    tx.commit().await?;
    Ok((actions::operation_status(&response.data), Json(response)))
}
async fn lookup(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: std::result::Result<Path<Uuid>, axum::extract::rejection::PathRejection>,
) -> ApiResult<Json<actions::OperationResponse>> {
    let mut tx = state.store.pool.begin().await?;
    let p = principal(&state, &mut tx, &headers).await?;
    let user = journal_user(&p);
    let Path(id) = path.map_err(|_| ApiError::invalid())?;
    let op = registry(&state, p.clone())?
        .for_user(&state, &user)
        .lookup_scoped(id)
        .await;
    let op = match (
        op,
        aq_supervisor_control::owner::approving_owner(&mut tx, &p).await,
    ) {
        // Commands sent through the owner bridge are in the approving owner's journal.
        (Err(e), Some(owner)) if e.status() == StatusCode::NOT_FOUND => {
            let found = actions::journal::lookup_for_authorization(&state.store.pool, owner, id);
            found.await?.and_then(|lookup| lookup.operation).ok_or(e)
        }
        (op, _) => op,
    };
    let op = match (op, p.project_id) {
        (Err(e), Some(project)) if e.status() == StatusCode::NOT_FOUND => {
            delivery_merge(&mut tx, project, id).await?.ok_or(e)
        }
        (op, _) => op,
    };
    let op = match op {
        Err(e) if e.status() == StatusCode::NOT_FOUND => {
            retain_operation(p.project_id, id)?.ok_or(e)
        }
        op => op,
    };
    let response = actions::response(&state, actions::with_delivery(&state, op?).await);
    tx.commit().await?;
    Ok(Json(response))
}

async fn delivery_merge(
    db: &mut sqlx::PgConnection,
    project: Uuid,
    id: Uuid,
) -> ApiResult<Option<actions::Operation>> {
    use actions::{Disposition, EntityRef, Recovery};
    use chrono::{DateTime, SecondsFormat, Utc};
    use sqlx::Row;

    let row = sqlx::query(
        "SELECT subject_id,status,request,output->>'reason' AS reason,created_at_ms,completed_at_ms
         FROM playbook_host_operations
         WHERE operation_id=$1 AND command_name='pull_request.merge' AND request->>'project'=$2",
    )
    .bind(id)
    .bind(project.to_string())
    .fetch_optional(db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let task: String = row.try_get("subject_id")?;
    let status: &str = row.try_get("status")?;
    let request: Value = row.try_get("request")?;
    let created: i64 = row.try_get("created_at_ms")?;
    let completed: Option<i64> = row.try_get("completed_at_ms")?;
    let timestamp = |ms| {
        DateTime::<Utc>::from_timestamp_millis(ms)
            .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true))
            .ok_or_else(ApiError::unavailable)
    };
    let (disposition, recovery) = match status {
        "running" => (Disposition::Pending, Recovery::LookupOriginal),
        "merged" => (Disposition::Confirmed, Recovery::None),
        "conflict" => (Disposition::Conflict, Recovery::RefreshAndReview),
        _ => (Disposition::Rejected, Recovery::None),
    };
    let request_digest = aq_playbook_domain::digest(&(
        "pull_request.merge",
        project,
        &task,
        &request["pull_request"],
        &request["expected_head_sha"],
        &request["pull_request_head"],
        &request["method"],
        &request["result_id"],
    ))
    .map_err(|_| ApiError::unavailable())?;
    Ok(Some(actions::Operation {
        operation_id: id,
        scope: Scope::Project {
            project_id: project,
        },
        disposition,
        request_digest,
        created_at: timestamp(created)?,
        updated_at: timestamp(completed.unwrap_or(created))?,
        subject_refs: vec![EntityRef {
            entity_type: "task".into(),
            id: task,
            revision: None,
        }],
        receipt_refs: vec![],
        affected_entities: vec![],
        recovery,
        current_versions: Default::default(),
        reason: row.try_get("reason")?,
        blocking_refs: vec![],
        settle_command: None,
        activation: None,
        delivery: None,
    }))
}

/// A `repo.retain_ref` operation the main follower sent this boot (see
/// `aq_delivery::main_sync::retain_state`). Scheduling diagnostics name these
/// IDs; aq-git cannot show one it refused before journaling. A project
/// supervisor sees only its project's operations. The answer carries bounded
/// codes only: the aq-git error code or source failure as `reason`, the
/// followed repository and ref, the retained head once complete, and the
/// operation state aq-git reported.
fn retain_operation(
    principal_project: Option<Uuid>,
    id: Uuid,
) -> ApiResult<Option<actions::Operation>> {
    use actions::{Disposition, EntityRef, Recovery};
    use aq_delivery::main_sync::{RetainState, retain_state};
    use chrono::{DateTime, SecondsFormat, Utc};

    let Some(op) = retain_state::operation(id)
        .filter(|op| principal_project.is_none_or(|project| project == op.project_id))
    else {
        return Ok(None);
    };
    let timestamp = |ms: u64| {
        i64::try_from(ms)
            .ok()
            .and_then(DateTime::<Utc>::from_timestamp_millis)
            .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true))
            .ok_or_else(ApiError::unavailable)
    };
    let (disposition, recovery) = match op.state {
        RetainState::Reading | RetainState::Busy | RetainState::Parked => {
            (Disposition::Pending, Recovery::LookupOriginal)
        }
        RetainState::Complete => (Disposition::Confirmed, Recovery::None),
        RetainState::Refused => (Disposition::Rejected, Recovery::None),
        RetainState::Failed => (Disposition::Unknown, Recovery::None),
    };
    let entity = |entity_type: &str, id: String, revision: Option<String>| {
        let entity = EntityRef {
            entity_type: entity_type.into(),
            id,
            revision,
        };
        entity.valid().then_some(entity)
    };
    let refusal = op.refusal.as_ref();
    let receipt_refs = [
        entity("git_ref", op.reference.clone(), None),
        op.head
            .clone()
            .and_then(|head| entity("commit", head, None)),
        refusal
            .and_then(|r| r.operation_state)
            .and_then(|state| entity("git_operation_state", state.into(), None)),
        entity(
            "retain_state",
            serde_json::to_value(op.state)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default(),
            Some(op.attempts.max(1).to_string()),
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    let reason = refusal
        .and_then(|r| r.code.clone())
        .or(op.failure.map(str::to_owned))
        .filter(|code| code.as_bytes().first().is_some_and(u8::is_ascii_lowercase));
    let request_digest = aq_playbook_domain::digest(&(
        "repo.retain_ref",
        op.project_id,
        op.repository_id,
        op.binding_generation,
        &op.reference,
        op.operation_id,
    ))
    .map_err(|_| ApiError::unavailable())?;
    Ok(Some(actions::Operation {
        operation_id: op.operation_id,
        scope: Scope::Project {
            project_id: op.project_id,
        },
        disposition,
        request_digest,
        created_at: timestamp(op.started_at_ms)?,
        updated_at: timestamp(op.updated_at_ms)?,
        subject_refs: entity(
            "repository",
            op.repository_id.to_string(),
            Some(op.binding_generation.to_string()),
        )
        .into_iter()
        .collect(),
        receipt_refs,
        affected_entities: vec![],
        recovery,
        current_versions: Default::default(),
        reason,
        blocking_refs: vec![],
        settle_command: None,
        activation: None,
        delivery: None,
    }))
}

/// Agent actions use an attempt-private journal and a fixed adapter set.
fn agent_registry(
    state: &AppState,
    ids: aq_agent_grants::AttemptIds,
    guards: std::collections::BTreeMap<Uuid, u64>,
    workspace: Option<Uuid>,
) -> ApiResult<Registry> {
    let mut registry = Registry::default();
    macro_rules! adapter {
        ($payload:ty) => {
            GraphAction::<$payload>::for_agent(state, ids, guards.clone(), workspace)
        };
    }
    registry.register(Single(adapter!(SingleGraph)))?;
    registry.register(adapter!(GraphCreate))?;
    registry.register(adapter!(TaskEdit))?;
    registry.register(adapter!(DependencyAdd))?;
    registry.register(adapter!(DependencyRemove))?;
    registry.register(adapter!(aq_human_work::Execution))?;
    Ok(registry)
}

async fn agent_user(state: &AppState, ids: aq_agent_grants::AttemptIds) -> ApiResult<User> {
    let collision: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id=$1)")
        .bind(ids.attempt_id)
        .fetch_one(&state.store.pool)
        .await?;
    if collision {
        return Err(ApiError::for_status(StatusCode::FORBIDDEN));
    }
    Ok(User {
        id: ids.attempt_id,
        email: String::new(),
        role: crate::store::Role::Viewer,
        issuer: None,
        subject: None,
    })
}

fn agent_response(state: &AppState, op: actions::Operation) -> axum::response::Response {
    use axum::response::IntoResponse;
    let response = actions::response(state, op);
    (
        actions::operation_status(&response.data),
        [
            ("X-AQ-Agent-API-Version", "1"),
            ("Cache-Control", "no-store"),
        ],
        Json(response),
    )
        .into_response()
}

pub(crate) async fn agent_lookup(
    state: &AppState,
    ids: aq_agent_grants::AttemptIds,
    operation: Uuid,
) -> ApiResult<axum::response::Response> {
    let registry = agent_registry(state, ids, Default::default(), None)?;
    let op = registry
        .for_user(state, &agent_user(state, ids).await?)
        .lookup_scoped(operation)
        .await?;
    Ok(agent_response(state, op))
}

pub(crate) async fn agent_replay(
    state: &AppState,
    ids: aq_agent_grants::AttemptIds,
    request: &ActionRequest,
) -> ApiResult<Option<axum::response::Response>> {
    let registry = agent_registry(state, ids, Default::default(), None)?;
    let scope = Scope::Project {
        project_id: ids.project_id,
    };
    registry
        .for_user(state, &agent_user(state, ids).await?)
        .replay_scoped(request, &scope)
        .await
        .map(|op| op.map(|op| agent_response(state, op)))
}

pub(crate) async fn agent_action(
    state: &AppState,
    ids: aq_agent_grants::AttemptIds,
    request: ActionRequest,
    guards: std::collections::BTreeMap<Uuid, u64>,
    workspace: Option<Uuid>,
    admission: actions::AgentAdmission<'_>,
) -> ApiResult<axum::response::Response> {
    let registry = agent_registry(state, ids, guards, workspace)?;
    let op = registry
        .for_user(state, &agent_user(state, ids).await?)
        .submit_scoped(request, Some(admission))
        .await?;
    Ok(agent_response(state, op))
}
