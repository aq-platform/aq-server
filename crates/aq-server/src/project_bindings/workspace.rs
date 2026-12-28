//! Task-scoped sibling source requests live in the execution layer. The target
//! binding supplies the repo, source policy and permissions; clients never name a
//! transport, local path, credential, or arbitrary ref.
use super::{Result, bad, conflict};
use crate::{
    AppState,
    agent_access::workspace::operation::{Operation, Receipt},
    authz::RequireOwner,
    error::{AppError, db},
};
use aq_project_policy::{
    ProjectRecord,
    workspace::{Access, Denial, Disposition, SourcePin},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;
pub(crate) mod creation;
pub(crate) mod dependency;
mod reapprove;
pub(crate) mod repin;
mod request_body;
mod source;
mod store;

pub(crate) use aq_project_policy::workspace::{Requirement, Service};
pub(crate) enum RequestBody {
    One(Requirement),
    Batch { workspace: Vec<Requirement> },
}
impl RequestBody {
    fn requirements(self) -> Result<Vec<Requirement>> {
        let list = match self {
            Self::One(req) => vec![req],
            Self::Batch { workspace } => workspace,
        };
        if list.is_empty() || !aq_project_policy::workspace::valid_list(&list) {
            return Err(bad(
                "workspace must name distinct projects and each service only once",
            ));
        }
        Ok(list)
    }
}
/// A withdrawal identifies the request, without requiring source access again.
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum Withdrawal {
    Source { target_project_id: Uuid },
    Service { service: Service },
}
#[derive(serde::Serialize, Deserialize)]
pub(crate) enum Selected {
    Source(SourcePin, Disposition),
    Postgres,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    decision: Resolution,
    project_revision: i64,
    commit_oid: String,
    access: Access,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Resolution {
    Approved,
    Denied,
}
pub(crate) fn owner_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/workspace-bindings/reapprove",
            post(reapprove::reapprove),
        )
        .route(
            "/api/projects/{home}/tasks/{task}/workspace",
            get(show).post(request),
        )
        .route(
            "/api/projects/{home}/tasks/{task}/workspace/withdraw",
            post(withdraw),
        )
        .route("/api/projects/{target}/workspace-requests", get(inbox))
        .route(
            "/api/projects/{target}/workspace-requests/{request}",
            get(review),
        )
        .route(
            "/api/projects/{target}/workspace-requests/{home}/{task}/decision",
            post(decide),
        )
}
async fn home_task(state: &AppState, home: Uuid, task: Uuid) -> Result<ProjectRecord> {
    let project = super::current(state, home).await?;
    let graph = state
        .agent_access
        .as_deref()
        .ok_or_else(|| AppError::Maintenance("Graph unavailable".into()))?;
    let node = crate::agent_access::human::graph_actions::current(
        graph,
        project.binding.graph_workspace_id,
        task,
        "task",
    )
    .await?;
    if node["metadata"]["aq:project_id"] != json!(home) {
        return Err(AppError::Forbidden(
            "task belongs to another project".into(),
        ));
    }
    Ok(project)
}
async fn show(
    State(s): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path((home, task)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>> {
    home_task(&s, home, task).await?;
    store::view(&s, home, task).await.map(Json)
}
async fn inbox(
    State(s): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path(target): Path<Uuid>,
) -> Result<Json<Value>> {
    super::current(&s, target).await?;
    store::inbox(&s, target).await.map(Json)
}
async fn review(
    State(s): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path((target, request)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>> {
    store::review(&s, target, request).await.map(Json)
}
async fn request(
    State(s): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Path((home, task)): Path<(Uuid, Uuid)>,
    Json(requirement): Json<RequestBody>,
) -> Result<Json<Value>> {
    let project = home_task(&s, home, task).await?;
    apply(
        &s,
        &project,
        task,
        requirement,
        Caller::Owner(actor.id),
        None,
    )
    .await
    .map(|receipt| Json(receipt.body))
}
async fn withdraw(
    State(s): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Path((home, task)): Path<(Uuid, Uuid)>,
    Json(body): Json<Withdrawal>,
) -> Result<Json<Value>> {
    let home = home_task(&s, home, task).await?;
    withdraw_request(&s, &home, task, body, Caller::Owner(actor.id))
        .await
        .map(Json)
}

pub(crate) async fn withdraw_request(
    s: &AppState,
    home: &ProjectRecord,
    task: Uuid,
    body: Withdrawal,
    caller: Caller<'_>,
) -> Result<Value> {
    let project = home.binding.project_id;
    let mut tx = s.store.pool.begin().await.map_err(db)?;
    caller.fence(s, &mut tx).await?;
    if let Caller::Owner(actor) = &caller
        && aq_supervisor_control::owner::fence(
            &mut tx,
            (s.clock)().timestamp_millis().max(0) as u64,
        )
        .await
        .map_err(|e| match e.0 {
            axum::http::StatusCode::UNAUTHORIZED => AppError::InvalidCredential(e.1.into()),
            axum::http::StatusCode::FORBIDDEN => AppError::Forbidden(e.1.into()),
            _ => AppError::Internal,
        })?
        .is_some_and(|owner| owner.id != *actor)
    {
        return Err(AppError::Forbidden(
            "supervisor owner authorization changed".into(),
        ));
    }

    store::lock_task(&mut tx, project, task).await?;
    store::fence(&mut tx, project, home.revision).await?;
    match body {
        Withdrawal::Source { target_project_id } => {
            sqlx::query("DELETE FROM task_workspace_sources WHERE home_project_id=$1 AND task_id=$2 AND target_project_id=$3")
                .bind(project).bind(task).bind(target_project_id).execute(&mut *tx).await.map_err(db)?;
        }
        Withdrawal::Service {
            service: Service::Postgres,
        } => {
            sqlx::query("DELETE FROM task_workspace_services WHERE home_project_id=$1 AND task_id=$2 AND service='postgres'")
                .bind(project).bind(task).execute(&mut *tx).await.map_err(db)?;
        }
    }
    tx.commit().await.map_err(db)?;
    aq_machine_control::skip_memo::forget(task);
    store::view(s, project, task).await
}

pub(crate) enum Caller<'a> {
    Owner(Uuid),
    Attempt(
        &'a crate::agent_access::grant_check::AgentCaller,
        &'a HeaderMap,
    ),
}
impl Caller<'_> {
    fn attempt(&self) -> Option<Uuid> {
        match self {
            Self::Attempt(a, _) => Some(a.ids.attempt_id),
            Self::Owner(_) => None,
        }
    }
    async fn fence(&self, s: &AppState, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        match self {
            Self::Owner(actor) => store::owner(tx, *actor).await,
            Self::Attempt(a, headers) => a
                .recheck_locked(s, headers, tx)
                .await
                .map(|_| ())
                .map_err(|_| AppError::Forbidden("workspace request credential changed".into())),
        }
    }
}

pub(crate) async fn apply(
    s: &AppState,
    home: &ProjectRecord,
    task: Uuid,
    req: RequestBody,
    caller: Caller<'_>,
    operation: Option<&Operation>,
) -> Result<Receipt> {
    let home_id = home.binding.project_id;
    if !home.binding.enabled || task.is_nil() {
        return Err(conflict("workspace home is unavailable"));
    }
    // Repeated requests reuse the retained pin even after the configured branch moves.
    // Preflight outside any DB transaction. The locked write checks both revisions again.
    let selected = select_all(s, home, task, &req.requirements()?).await?;
    let mut tx = s.store.pool.begin().await.map_err(db)?;
    caller.fence(s, &mut tx).await?;
    if let Some(operation) = operation
        && let Some(receipt) = operation.lock_and_replay(&mut tx).await?
    {
        return Ok(receipt);
    }
    store::lock_task(&mut tx, home_id, task).await?;
    store::fence(&mut tx, home_id, home.revision).await?;
    for requirement in &selected {
        requirement.fence(&mut tx).await?;
    }
    let predecessor=match caller.attempt(){
        Some(attempt)=>Some(attempt),
        None=>sqlx::query_scalar("SELECT a.attempt_id FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
          WHERE a.holds_task AND a.task_id=$1 AND l.launch_manifest#>>'{bindings,project_id}'=$2
            AND NOT EXISTS(SELECT 1 FROM profiled_result_heads h WHERE h.attempt_id=a.attempt_id)")
          .bind(task).bind(home_id.to_string()).fetch_optional(&mut *tx).await.map_err(db)?,
    };
    for requirement in selected {
        requirement
            .save(&mut tx, home_id, task, predecessor)
            .await?;
    }
    let receipt = Receipt {
        status: StatusCode::OK,
        body: store::view_on(&mut tx, home_id, task).await?,
    };
    if let Some(operation) = operation {
        operation.save(&mut tx, &receipt).await?;
    }
    tx.commit().await.map_err(db)?;
    Ok(receipt)
}
/// Fence a binding revision for a caller outside this module.
pub(crate) async fn fence_binding(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    revision: u64,
) -> Result<()> {
    store::fence(tx, id, revision).await
}
async fn decide(
    State(s): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Path((target, home, task)): Path<(Uuid, Uuid, Uuid)>,
    Json(action): Json<Decision>,
) -> Result<Json<Value>> {
    let mut tx = s.store.pool.begin().await.map_err(db)?;
    store::owner(&mut tx, actor.id).await?;
    store::lock_task(&mut tx, home, task).await?;
    let revision =
        u64::try_from(action.project_revision).map_err(|_| bad("invalid project revision"))?;
    store::fence(&mut tx, target, revision).await?;
    store::decision(&mut tx, actor.id, (target, home, task), &action).await?;
    tx.commit().await.map_err(db)?;
    // A target owner's decision response only includes its own row. Other sibling
    // repositories and services belong to the home project.
    store::target_view(&s, home, task, target).await.map(Json)
}

async fn select_all(
    s: &AppState,
    home: &ProjectRecord,
    task: Uuid,
    requested: &[Requirement],
) -> Result<Vec<Selected>> {
    // Check services before retaining any sibling source pins in a batch.
    if requested
        .iter()
        .any(|r| matches!(r, Requirement::Service { .. }))
    {
        if !cfg!(feature = "project_environments") {
            return Err(AppError::WorkspaceServicesUnsupported);
        }
        if !crate::task_workspace_resume::available_services(s, &home.binding)
            .await?
            .contains("postgres")
        {
            return Err(AppError::WorkspaceServiceUnavailable);
        }
    }
    let mut requirements = Vec::with_capacity(requested.len());
    let mut repositories = std::collections::BTreeSet::new();
    for requirement in requested {
        let selected = select(s, home, task, *requirement).await?;
        if let Selected::Source(pin, _) = &selected
            && !repositories.insert(pin.repository_id)
        {
            return Err(bad(
                "workspace projects must refer to distinct repositories",
            ));
        }
        requirements.push(selected);
    }
    Ok(requirements)
}
async fn select(
    s: &AppState,
    home: &ProjectRecord,
    task: Uuid,
    req: Requirement,
) -> Result<Selected> {
    match req {
        Requirement::Source {
            target_project_id,
            access,
        } => {
            let target = super::current(s, target_project_id).await.map_err(|e| match e {
                AppError::NotFound(_) => AppError::NotFound(
                    "Workspace target binding not found. Use task.workspace.targets to list requestable projects.".into(),
                ),
                AppError::BadRequest(_) => bad(
                    "Invalid workspace target; use task.workspace.targets to list requestable projects",
                ),
                other => other,
            })?;
            let (pin, decision) =
                requestable(s, home, task, &target, access)
                    .await
                    .map_err(|e| match e {
                        AppError::Forbidden(reason) => AppError::Forbidden(format!(
                            "{reason}; use task.workspace.targets to list requestable projects"
                        )),
                        AppError::Conflict(reason) => conflict(&format!(
                            "{reason}; use task.workspace.targets to list requestable projects"
                        )),
                        other => other,
                    })?;
            Ok(Selected::Source(pin, decision))
        }
        Requirement::Service {
            service: Service::Postgres,
        } => Ok(Selected::Postgres),
    }
}
impl Selected {
    async fn fence(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        if let Self::Source(p, _) = self {
            store::fence(tx, p.project_id, p.project_revision).await?;
        }
        Ok(())
    }
    async fn save(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        home_id: Uuid,
        task: Uuid,
        attempt: Option<Uuid>,
    ) -> Result<()> {
        if let Self::Source(pin, decision) = self {
            store::request(tx, home_id, task, pin, *decision, attempt).await?;
        } else {
            sqlx::query("INSERT INTO task_workspace_services(home_project_id,task_id,service,requested_attempt_id) VALUES($1,$2,'postgres',$3) ON CONFLICT DO NOTHING")
            .bind(home_id).bind(task).bind(attempt).execute(&mut **tx).await.map_err(db)?;
        }
        Ok(())
    }
}

/// Discovery answers inside the general lane's 15 s deadline: a few targets at
/// a time, one source check per target, and no check past this budget. A
/// target still unchecked at the budget is left out; requests re-check it.
const DISCOVERY_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);
const DISCOVERY_CONCURRENCY: usize = 4;

/// Project metadata only; never serialize bindings, adapter references or ceilings.
pub(crate) async fn targets(s: &AppState, home: &ProjectRecord, task: Uuid) -> Result<Value> {
    use futures_util::StreamExt;
    let rows = sqlx::query("SELECT revision,binding,validated_at_ms,binding_observation FROM project_execution_bindings ORDER BY project_id")
        .fetch_all(&s.store.pool).await.map_err(db)?;
    let deadline = tokio::time::Instant::now() + DISCOVERY_BUDGET;
    let checks = rows.into_iter().map(|row| async move {
        let target = super::record(row)?;
        let project = target.binding.project_id;
        let checked = tokio::time::timeout_at(deadline, listed(s, home, task, target)).await;
        checked.unwrap_or_else(|_| {
            tracing::warn!(%project, "workspace target check exceeded the discovery budget");
            Ok(None)
        })
    });
    let mut checks = futures_util::stream::iter(checks).buffered(DISCOVERY_CONCURRENCY);
    let mut items = Vec::new();
    while let Some(item) = checks.next().await {
        items.extend(item?);
    }
    Ok(json!({"items": items}))
}

/// One target as discovery lists it, or none when it grants this task nothing.
async fn listed(
    s: &AppState,
    home: &ProjectRecord,
    task: Uuid,
    target: ProjectRecord,
) -> Result<Option<Value>> {
    let skipped = |e: &AppError| {
        matches!(
            e,
            AppError::Forbidden(_) | AppError::TargetShareNotGranted(_) | AppError::Conflict(_)
        )
    };
    let mut access = Vec::new();
    for mode in aq_project_policy::workspace::requestable_access(home, &target) {
        match eligible(s, home, task, &target, mode).await {
            Ok(_) => access.push(mode),
            Err(e) if skipped(&e) => {}
            Err(e) => return Err(e),
        }
    }
    let Some(&mode) = access.first() else {
        return Ok(None);
    };
    // Every access mode pins the same source, so it is checked once.
    let home_id = home.binding.project_id;
    let purpose = source::Purpose::Discovery;
    if let Err(e) = source::select(s, home_id, task, &target, mode, purpose).await {
        return if skipped(&e) { Ok(None) } else { Err(e) };
    }
    let binding = &target.binding;
    let metadata = aq_delivery::commands::onboarded_target(
        &s.store.pool,
        binding.project_id,
        aq_delivery::commands::GitTarget {
            repository_id: binding.repository_id,
            binding_generation: binding.repository_binding_generation,
        },
    )
    .await
    .map_err(db)?;
    Ok(Some(json!({
        "project_id": binding.project_id,
        "label": binding.name,
        "repository": metadata.as_ref().map(|m| format!("{}/{}", m.github.owner, m.github.name)),
        "default_branch": metadata.as_ref().map(|m| &m.default_branch),
        "access": access,
    })))
}

/// A request's eligibility and its pinned, retained source.
async fn requestable(
    s: &AppState,
    home: &ProjectRecord,
    task: Uuid,
    target: &ProjectRecord,
    access: Access,
) -> Result<(SourcePin, Disposition)> {
    let disposition = eligible(s, home, task, target, access).await?;
    let home_id = home.binding.project_id;
    let pin = source::select(s, home_id, task, target, access, source::Purpose::Request).await?;
    Ok((pin, disposition))
}

/// Share one task-specific eligibility rule between discovery and requests:
/// the policy and this task's existing requests allow `access` to `target`.
async fn eligible(
    s: &AppState,
    home: &ProjectRecord,
    task: Uuid,
    target: &ProjectRecord,
    access: Access,
) -> Result<Disposition> {
    let disposition = aq_project_policy::workspace::request_disposition(home, target, access)
        .map_err(|denial| match denial {
            Denial::Ineligible(reason) => AppError::Forbidden(reason.into()),
            Denial::ShareNotGranted => {
                let (target_grants, home_grants) = match access {
                    Access::Read => (
                        "workspace.share.read, workspace.share.write, or workspace.share.request",
                        "workspace.share.read or workspace.share.request",
                    ),
                    Access::Write => (
                        "workspace.share.write or workspace.share.request",
                        "workspace.share.request",
                    ),
                };
                AppError::TargetShareNotGranted(format!(
                    "Workspace access requires {target_grants} on the target binding scoped to project:{} or {home_grants} on the home binding scoped to project:{}. Use task.workspace.targets to list requestable projects.",
                    home.binding.project_id, target.binding.project_id
                ))
            }
        })?;
    let rows: Vec<(Uuid, i64, String, String, Uuid)> = sqlx::query_as(
        "SELECT target_project_id,project_revision,access,state,repository_id FROM task_workspace_sources WHERE home_project_id=$1 AND task_id=$2",
    ).bind(home.binding.project_id).bind(task).fetch_all(&s.store.pool).await.map_err(db)?;
    if let Some((_, revision, previous, state, _)) =
        rows.iter().find(|r| r.0 == target.binding.project_id)
    {
        let same_revision = *revision as u64 == target.revision;
        let same_access = *previous
            == if access == Access::Read {
                "read"
            } else {
                "write"
            };
        if same_revision && !same_access && (access == Access::Read || state == "denied") {
            return Err(AppError::Forbidden(
                "workspace access differs from the existing request".into(),
            ));
        }
    } else if rows.iter().any(|r| r.4 == target.binding.repository_id) {
        return Err(AppError::Forbidden(
            "sibling project aliases an existing workspace repository".into(),
        ));
    } else if rows.len() >= 16 {
        return Err(AppError::Forbidden(
            "a task may request up to 16 sibling projects".into(),
        ));
    }
    Ok(disposition)
}

/// Check structured scope before presenting the corresponding owner choice.
pub(crate) async fn validate_owner_approval(
    state: &AppState,
    scope: &aq_wait_engine::question::WorkspaceApproval,
) -> Result<()> {
    let home = home_task(state, scope.home_project_id, scope.task_id).await?;
    let target = super::current(state, scope.target_project_id).await?;
    if home.binding.graph_workspace_id != scope.workspace_id
        || target.revision != scope.target_project_revision
        || scope.access != "read"
    {
        return Err(bad(
            "workspace approval must name the exact current read scope",
        ));
    }
    aq_project_policy::workspace::request_disposition(&home, &target, Access::Read).map_err(
        |_| AppError::Forbidden("workspace sharing policy refuses approved scope".into()),
    )?;
    Ok(())
}
