//! Owner-authorized read projection. Graph service credentials never leave AQ.
mod admission;
mod commands;
pub(crate) mod comments;
mod cross_project;
pub(crate) mod milestones;
pub(crate) mod pause;
use aq_human_work::graph_page::{self as cursor, Page};
pub(crate) use commands::action::TaskCreate;
pub(crate) mod enqueue;
pub(crate) mod graph_actions;
pub mod offer_waits;
mod overview;
#[cfg(feature = "project_environments")]
pub mod placement;
mod source_waits;
pub(crate) mod task_execution;
pub(crate) mod task_references;
pub mod task_termination;
mod work;
use super::{Runtime, contract};
use crate::{
    AppState,
    authz::RequireOwner,
    error::AppError,
    project_bindings::{self, domain::ProjectRecord},
    store::User,
};
use aq_human_work::task_list;
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request, State},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;
type Result<T> = std::result::Result<T, AppError>;
fn invalid() -> AppError {
    AppError::BadRequest("invalid bounded human Graph read".into())
}
fn unavailable() -> AppError {
    AppError::IdentityUnavailable("Graph read unavailable".into())
}
fn conflict() -> AppError {
    AppError::Conflict("project, authorization or cursor changed; restart this read".into())
}
fn stamp(state: &AppState) -> i64 {
    (state.clock)().timestamp_millis()
}
/// Human Graph reads: 4 run (one per pooled connection), 12 more wait up to
/// [`crate::read_gate::QUEUE_WAIT`]; see docs/development.md "Read capacity".
const RUNNING: usize = 4;
pub struct ReadRuntime {
    pool: PgPool,
    gate: crate::read_gate::ReadGate,
    cursors: cursor::Codec,
}
impl ReadRuntime {
    /// Internal aggregate readers share their existing bounded SQL pool.
    pub(crate) fn with_pool(pool: PgPool) -> Self {
        Self {
            pool,
            gate: crate::read_gate::ReadGate::new(RUNNING, 12),
            cursors: cursor::Codec::default(),
        }
    }
    pub(crate) fn new(state: &AppState) -> Self {
        Self {
            pool: PgPoolOptions::new()
                .max_connections(RUNNING as u32)
                .acquire_timeout(Duration::from_millis(500))
                .idle_timeout(aq_machine_control::connections::SECONDARY_IDLE)
                .connect_lazy_with(
                    state
                        .store
                        .pool
                        .connect_options()
                        .as_ref()
                        .clone()
                        .application_name("aq-human-graph-read"),
                ),
            gate: crate::read_gate::ReadGate::new(RUNNING, 12),
            cursors: cursor::Codec::default(),
        }
    }
}
pub fn task_create_available(state: &AppState) -> bool {
    state
        .agent_access
        .as_deref()
        .is_some_and(|rt| rt.mutation_actor.is_some())
}
pub fn routes(state: &AppState) -> Router<AppState> {
    let runtime = Arc::new(ReadRuntime::new(state));
    Router::new()
        .route("/api/human/overview/tasks", get(overview::read))
        .route("/api/human/work/tasks", get(all_tasks))
        .route("/api/human/work/label-progress", get(label_progress))
        .route("/api/human/work/label-durations", get(label_durations))
        .route("/api/human/work/project-durations", get(project_durations))
        .route(
            "/api/human/projects/{project}/tasks",
            get(tasks).post(commands::create),
        )
        .route(
            "/api/human/projects/{project}/workers/{node}/launch",
            axum::routing::post(commands::launch::create),
        )
        .route(
            "/api/human/workers/{node}/launch-projects",
            get(commands::launch::projects),
        )
        .route(
            "/api/human/projects/{project}/cross-project-dependencies",
            get(cross_project::project),
        )
        .route(
            "/api/human/projects/{project}/tasks/{node}/cross-project-dependencies",
            get(cross_project::task).post(cross_project::edit),
        )
        .route("/api/human/operations/{operation}", get(commands::lookup))
        .route(
            "/api/human/operations/{operation}/recover",
            axum::routing::post(commands::recover),
        )
        .layer(axum::extract::DefaultBodyLimit::max(65536))
        .route("/api/human/projects/{project}/tasks/{node}", get(task))
        .route(
            "/api/human/projects/{project}/tasks/{node}/graph",
            get(graph),
        )
        .route(
            "/api/human/projects/{project}/tasks/{node}/work",
            get(work::work),
        )
        .route(
            "/api/human/projects/{project}/tasks/{node}/admission",
            get(admission::read),
        )
        .route(
            "/api/human/projects/{project}/tasks/{node}/history",
            get(work::history),
        )
        .route(
            "/api/human/projects/{project}/tasks/{node}/summary",
            get(work::summary),
        )
        .route(
            "/api/human/projects/{project}/tasks/{node}/comments",
            get(comments::read),
        )
        .route("/api/human/projects/{project}/knowledge", get(knowledge))
        .route(
            "/api/human/projects/{project}/knowledge/{node}",
            get(document),
        )
        .layer(Extension(runtime.clone()))
        .layer(middleware::from_fn_with_state(runtime, gate))
        .merge(crate::profiled_execution::human_results::routes())
}
async fn gate(State(r): State<Arc<ReadRuntime>>, request: Request, next: Next) -> Response {
    let Some(_permits) = r.gate.enter().await else {
        return unavailable().into_response();
    };
    match tokio::time::timeout(Duration::from_secs(5), next.run(request)).await {
        Ok(mut response) => {
            response
                .headers_mut()
                .insert("cache-control", "no-store".parse().unwrap());
            response
        }
        Err(_) => unavailable().into_response(),
    }
}
use aq_human_work::projection::{Envelope, Project};
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    revision: Option<u64>,
}
struct Access {
    actor: User,
    record: ProjectRecord,
    requested: i64,
}
async fn owner(r: &ReadRuntime, actor: &User) -> Result<()> {
    let row = sqlx::query("SELECT role,email,issuer,subject FROM users WHERE id=$1")
        .bind(actor.id)
        .fetch_optional(&r.pool)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(conflict)?;
    if row.get::<String, _>("role") != "owner"
        || row.get::<String, _>("email") != actor.email
        || row.get::<Option<String>, _>("issuer") != actor.issuer
        || row.get::<Option<String>, _>("subject") != actor.subject
    {
        return Err(conflict());
    }
    Ok(())
}
pub(crate) async fn authorize_project(state: &AppState, actor: &User, project: Uuid) -> Result<()> {
    let runtime = ReadRuntime::new(state);
    access(state, &runtime, actor.clone(), project)
        .await
        .map(|_| ())
}
/// Reuse the bounded current-project and Graph task read for feedback references.
pub(crate) async fn authorize_task(
    state: &AppState,
    actor: &User,
    project: Uuid,
    task: Uuid,
) -> Result<()> {
    let runtime = ReadRuntime::new(state);
    detail(state, &runtime, actor.clone(), project, task, "task", None)
        .await
        .map(|_| ())
}
/// Bounded task title and direct downstream reach for decision views.
#[derive(Clone, Debug)]
pub(crate) struct TaskBrief {
    pub title: Option<String>,
    pub blocked_tasks: u32,
    pub truncated: bool,
}
/// One authorized depth-1 outgoing context read of a task node. `blocks`
/// edges run from the blocker (source) to the blocked task (target).
pub(crate) async fn task_brief(
    state: &AppState,
    r: &ReadRuntime,
    actor: &User,
    project: Uuid,
    task: Uuid,
) -> Result<TaskBrief> {
    if task.is_nil() {
        return Err(invalid());
    }
    let a = access(state, r, actor.clone(), project).await?;
    let w = a.record.binding.graph_workspace_id;
    let raw = runtime(state)?
        .human_get(
            &format!("/v1/workspaces/{w}/nodes/{task}/context"),
            &[
                ("depth".into(), "1".into()),
                (
                    "limit".into(),
                    crate::role_settings::graph_limits(state)
                        .await
                        .map_err(|_| unavailable())?
                        .context_relationship_limit
                        .to_string(),
                ),
                ("max_bytes".into(), "262144".into()),
                ("direction".into(), "outgoing".into()),
            ],
            262144,
        )
        .await?;
    if !contract::upstream_valid("Context", &raw) || raw["node"]["id"] != json!(task) {
        return Err(unavailable());
    }
    let root = node(&raw["node"], w, "task")?;
    let blocked_tasks = aq_human_work::blocked_by(&raw, w, task).ok_or_else(unavailable)?;
    fence_records(r, &a.actor, std::slice::from_ref(&a.record)).await?;
    Ok(TaskBrief {
        title: root["title"].as_str().map(str::to_owned),
        blocked_tasks,
        truncated: raw["truncated"].as_bool().ok_or_else(unavailable)?,
    })
}
async fn access(state: &AppState, r: &ReadRuntime, actor: User, project: Uuid) -> Result<Access> {
    if project.is_nil() {
        return Err(invalid());
    }
    owner(r, &actor).await?;
    let mut view = state.clone();
    view.store.pool = r.pool.clone();
    let record = project_bindings::current(&view, project).await?;
    if record.binding.graph_workspace_id.is_nil()
        || record.binding.graph_adapter_reference != "aq.graph.configured"
    {
        return Err(unavailable());
    }
    Ok(Access {
        actor,
        record,
        requested: stamp(state),
    })
}
async fn fence_records(r: &ReadRuntime, actor: &User, records: &[ProjectRecord]) -> Result<()> {
    task_list::fence_records(&r.pool, &work_owner(actor), records)
        .await
        .map_err(AppError::from)
}
fn work_owner(actor: &User) -> task_list::Owner<'_> {
    task_list::Owner {
        id: actor.id,
        email: &actor.email,
        issuer: actor.issuer.as_deref(),
        subject: actor.subject.as_deref(),
    }
}
impl From<task_list::Error> for AppError {
    fn from(error: task_list::Error) -> AppError {
        match error {
            task_list::Error::Invalid => invalid(),
            task_list::Error::Changed => conflict(),
            task_list::Error::Unavailable => unavailable(),
        }
    }
}
async fn finish(
    state: &AppState,
    r: &ReadRuntime,
    a: Access,
    mut data: Value,
) -> Result<Json<Envelope>> {
    aq_human_work::attribution::records(
        &r.pool,
        (
            a.record.binding.project_id,
            a.record.binding.graph_workspace_id,
        ),
        state
            .agent_access
            .as_ref()
            .and_then(|rt| rt.mutation_actor.as_deref()),
        &mut data,
    )
    .await
    .map_err(|_| unavailable())?;
    fence_records(r, &a.actor, std::slice::from_ref(&a.record)).await?;
    let now = stamp(state);
    if now < a.requested || now - a.requested >= 5000 {
        return Err(unavailable());
    }
    let project = Project {
        id: a.record.binding.project_id,
        name: a.record.binding.name,
        revision: a.record.revision.to_string(),
        workspace_id: a.record.binding.graph_workspace_id,
    };
    Envelope::bounded(project, now, data)
        .map(Json)
        .ok_or_else(unavailable)
}
impl Runtime {
    pub(super) async fn human_get(
        &self,
        path: &str,
        query: &[(String, String)],
        max: usize,
    ) -> Result<Value> {
        let request = self
            .client
            .get(self.url.join(path).map_err(|_| invalid())?)
            .query(query);
        self.human_response(request, max).await
    }
    /// Requires an optional Graph read feature (`GET /v1/capabilities`). A
    /// Graph that predates it answers 404 and may ignore an unknown label, so
    /// a filtered read is unavailable there rather than silently unfiltered.
    pub(super) async fn require_capability(&self, name: &str) -> Result<()> {
        let raw = self
            .human_get("/v1/capabilities", &[], 4096)
            .await
            .map_err(|_| unavailable())?;
        let listed = raw["capabilities"]
            .as_array()
            .is_some_and(|names| names.iter().any(|n| n == name));
        (raw["api_version"] == "1" && listed)
            .then_some(())
            .ok_or_else(unavailable)
    }
    async fn human_response(&self, request: reqwest::RequestBuilder, max: usize) -> Result<Value> {
        let bytes = aq_human_http::graph::read(request.bearer_auth(&self.token), max)
            .await
            .map_err(|e| match e {
                aq_human_http::Error::Status(404) => {
                    AppError::NotFound("Graph record not found".into())
                }
                _ => unavailable(),
            })?;
        // Same strict duplicate-key/depth parser as the existing scheduling reader.
        super::scheduling::parse::parse(&bytes).map_err(|_| unavailable())
    }
}
async fn all_tasks(
    State(s): State<AppState>,
    Extension(r): Extension<Arc<ReadRuntime>>,
    RequireOwner(u): RequireOwner,
    q: std::result::Result<
        Query<aq_human_work::task_list::Query>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Result<Json<aq_human_work::task_list::Reply>> {
    let Query(q) = q.map_err(|_| invalid())?;
    q.check()?;
    let graph = runtime(&s)?;
    if q.label().is_some() {
        graph.require_capability("task-list.label").await?;
    }
    let url = graph.url.join("/v1/task-list").map_err(|_| unavailable())?;
    let mut view = s.clone();
    view.store.pool = r.pool.clone();
    let reader = TaskListRead { graph, url };
    let assess = ListAssess {
        state: &s,
        view: &view,
        pool: &r.pool,
        requested: stamp(&s),
    };
    task_list::read(
        task_list::ReadAt {
            pool: &r.pool,
            cursors: &r.cursors.shared,
            now_ms: stamp(&s),
        },
        work_owner(&u),
        q,
        &reader,
        &assess,
    )
    .await
    .map(Json)
    .map_err(AppError::from)
}
/// Graph's `POST /v1/task-list`, with AQ's service credential.
struct TaskListRead<'a> {
    graph: &'a Runtime,
    url: reqwest::Url,
}
impl task_list::GraphRead for TaskListRead<'_> {
    async fn read(&self, body: Value) -> std::result::Result<Value, task_list::Error> {
        let request = self.graph.client.post(self.url.clone()).json(&body);
        self.graph
            .human_response(request, 524288)
            .await
            .map_err(|_| task_list::Error::Unavailable)
    }
}
/// The all-project list's readiness: each project's current record, then the
/// work read's computation for each open task.
struct ListAssess<'a> {
    state: &'a AppState,
    /// The state with the read pool, for current project records.
    view: &'a AppState,
    pool: &'a PgPool,
    requested: i64,
}
impl task_list::Assess for ListAssess<'_> {
    async fn assess(
        &self,
        tasks: Vec<task_list::OpenTask>,
    ) -> std::result::Result<std::collections::HashMap<Uuid, Value>, task_list::Error> {
        let mut records = std::collections::HashMap::new();
        for t in &tasks {
            if let std::collections::hash_map::Entry::Vacant(entry) = records.entry(t.project) {
                let record = project_bindings::current(self.view, t.project)
                    .await
                    .map_err(|_| task_list::Error::Changed)?;
                entry.insert(record);
            }
        }
        let mut list = Vec::with_capacity(tasks.len());
        for t in tasks {
            let record = &records[&t.project];
            if record.binding.graph_workspace_id != t.workspace {
                return Err(task_list::Error::Changed);
            }
            list.push(work::ListTask {
                record,
                id: t.id,
                task_state: t.task_state,
            });
        }
        let found = work::list_readiness(self.state, self.pool, self.requested, list)
            .await
            .map_err(|_| task_list::Error::Unavailable)?;
        Ok(found.into_iter().map(|(id, (r, _))| (id, r)).collect())
    }
}
/// Task progress by label across the owner's Graph-bound projects.
async fn label_progress(
    State(s): State<AppState>,
    Extension(r): Extension<Arc<ReadRuntime>>,
    RequireOwner(u): RequireOwner,
    q: std::result::Result<
        Query<aq_human_work::label_progress::Query>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Result<Json<aq_human_work::label_progress::Reply>> {
    let Query(q) = q.map_err(|_| invalid())?;
    q.check()?;
    let graph = runtime(&s)?;
    let url = graph
        .url
        .join("/v1/label-progress")
        .map_err(|_| unavailable())?;
    aq_human_work::label_progress::read(&r.pool, work_owner(&u), q, async |body| {
        // A Graph without the read answers 404: unavailable, as any failure.
        graph
            .human_response(graph.client.post(url).json(&body), 1_048_576)
            .await
            .map_err(|_| task_list::Error::Unavailable)
    })
    .await
    .map(Json)
    .map_err(AppError::from)
}
/// Completed-task durations and remaining story points of one label in one
/// of the owner's Graph-bound projects (`human-work-label-durations-1`).
async fn label_durations(
    State(s): State<AppState>,
    Extension(r): Extension<Arc<ReadRuntime>>,
    RequireOwner(u): RequireOwner,
    q: std::result::Result<
        Query<aq_human_work::label_durations::Query>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Result<Json<aq_human_work::label_durations::Reply>> {
    let Query(q) = q.map_err(|_| invalid())?;
    q.check()?;
    let graph = runtime(&s)?;
    // A Graph without label-filtered node lists could ignore the label.
    graph.require_capability("nodes.label").await?;
    aq_human_work::label_durations::read(&r.pool, work_owner(&u), q, &DurationsGraph(graph))
        .await
        .map(Json)
        .map_err(AppError::from)
}
/// Completed-task durations and remaining story points of one project.
async fn project_durations(
    State(s): State<AppState>,
    Extension(r): Extension<Arc<ReadRuntime>>,
    RequireOwner(u): RequireOwner,
    q: std::result::Result<
        Query<aq_human_work::label_durations::ProjectQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Result<Json<aq_human_work::label_durations::ProjectReply>> {
    let Query(q) = q.map_err(|_| invalid())?;
    q.check()?;
    let graph = runtime(&s)?;
    aq_human_work::label_durations::read_project(&r.pool, work_owner(&u), q, &DurationsGraph(graph))
        .await
        .map(Json)
        .map_err(AppError::from)
}
/// The duration reads' Graph GETs, checked against Graph's schemas.
struct DurationsGraph<'a>(&'a Runtime);
impl aq_human_work::label_durations::Graph for DurationsGraph<'_> {
    fn get(
        &self,
        path: String,
        query: Vec<(String, String)>,
        schema: &'static str,
    ) -> aq_human_work::label_durations::GraphFuture<'_> {
        Box::pin(async move {
            let raw = (self.0.human_get(&path, &query, 1_000_000).await)
                .map_err(|_| task_list::Error::Unavailable)?;
            contract::upstream_valid(schema, &raw)
                .then_some(raw)
                .ok_or(task_list::Error::Unavailable)
        })
    }
}
fn runtime(state: &AppState) -> Result<&Runtime> {
    state.agent_access.as_deref().ok_or_else(unavailable)
}
fn node(raw: &Value, workspace: Uuid, kind: &str) -> Result<Value> {
    if !contract::upstream_valid("Node", raw)
        || raw["workspace_id"] != json!(workspace)
        || raw["kind"] != kind
        || raw["deleted"] != false
    {
        return Err(unavailable());
    }
    aq_human_work::projection::node(raw, kind).ok_or_else(unavailable)
}
fn carries_label(raw: &Value, label: &str) -> bool {
    raw["labels"]
        .as_array()
        .is_some_and(|labels| labels.iter().any(|v| v == label))
}

async fn list(
    state: &AppState,
    r: &ReadRuntime,
    actor: User,
    project: Uuid,
    page: Page,
    kind: &str,
    readiness: bool,
) -> Result<Json<Envelope>> {
    let limit = page.limit.unwrap_or(25);
    let label = page.label.as_deref();
    if !page.valid(kind) {
        return Err(invalid());
    }
    let a = access(state, r, actor, project).await?;
    let binding = cursor::Binding {
        actor: a.actor.id,
        project,
        revision: a.record.revision,
        workspace: a.record.binding.graph_workspace_id,
        // A readiness page's cursor is bound to its state filter and order.
        kind: match page.by_readiness() {
            true => format!(
                "{kind}:{}:{}",
                page.state.as_deref().unwrap_or("open"),
                page.sort.as_deref().unwrap_or("updated")
            ),
            false => kind.into(),
        },
        limit,
        q: page.q.clone(),
        label: page.label.clone(),
    };
    if kind == "task" && page.by_readiness() {
        return readiness_page(state, r, a, page, binding).await;
    }
    let mut query = vec![
        ("kind".into(), kind.into()),
        ("limit".into(), limit.to_string()),
    ];
    if let Some(token) = page.cursor {
        query.push((
            "cursor".into(),
            r.cursors.decode(&token, &binding, stamp(state))?,
        ))
    }
    if let Some(q) = page.q {
        query.push(("q".into(), q))
    }
    let endpoint = if binding.q.is_some() {
        // Graph search has no label filter: AQ keeps only labelled results below.
        "search"
    } else {
        if let Some(label) = label {
            runtime(state)?.require_capability("nodes.label").await?;
            query.push(("label".into(), label.into()));
        }
        "nodes"
    };
    let raw = runtime(state)?
        .human_get(
            &format!("/v1/workspaces/{}/{endpoint}", binding.workspace),
            &query,
            1_000_000,
        )
        .await?;
    if !contract::upstream_valid("NodePage", &raw) {
        return Err(unavailable());
    }
    let rows = raw["items"].as_array().ok_or_else(unavailable)?;
    if rows.len() > usize::from(limit) {
        return Err(unavailable());
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut items = Vec::new();
    for value in rows {
        let raw = value;
        match label {
            Some(l) if !carries_label(raw, l) && binding.q.is_some() => continue,
            // Graph's /nodes returned a row without the label it was asked for.
            Some(l) if !carries_label(raw, l) => return Err(unavailable()),
            _ => {}
        }
        let mut value = node(raw, binding.workspace, kind)?;
        if !seen.insert(value["id"].as_str().ok_or_else(unavailable)?.to_owned()) {
            return Err(unavailable());
        }
        if kind == "task" {
            crate::role_settings::show(&mut value, raw, &a.record.binding.default_role);
        }
        items.push(value)
    }
    let next = match raw["next_cursor"].as_str() {
        Some(c) => Some(r.cursors.encode(&binding, c, stamp(state))?),
        None => None,
    };
    let mut data = json!({"items":items,"next_cursor":next});
    if kind == "task" {
        let ids: Vec<Uuid> = items
            .iter()
            .map(|i| {
                i["id"]
                    .as_str()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(unavailable)
            })
            .collect::<Result<_>>()?;
        data["executions"] = json!(work::executions(&r.pool, project, &ids).await?);
        if readiness {
            // Additive on Graph's page: when the open tasks' readiness cannot
            // be read, the page keeps its rows without the optional fields.
            let mut rows = data["items"].as_array().ok_or_else(unavailable)?.clone();
            let shown = async {
                let open = OpenTasks::read(state, r, &a, &binding).await?;
                let counts = open.counts(None);
                open.show(state, r, &a, &mut rows).await?;
                Ok::<_, AppError>(counts)
            };
            if let Ok(counts) = shown.await {
                data["items"] = json!(rows);
                data["state_counts"] = counts;
            }
        }
    }
    finish(state, r, a, data).await
}

/// The open tasks of one project's filtered task list with the work read's
/// readiness of each.
struct OpenTasks {
    open: task_list::Open,
    readiness: std::collections::HashMap<Uuid, (Value, Option<Value>)>,
}
impl OpenTasks {
    async fn read(
        state: &AppState,
        r: &ReadRuntime,
        a: &Access,
        binding: &cursor::Binding,
    ) -> Result<Self> {
        let graph = runtime(state)?;
        let url = graph.url.join("/v1/task-list").map_err(|_| unavailable())?;
        let workspaces = std::collections::BTreeSet::from([a.record.binding.graph_workspace_id]);
        let reader = TaskListRead { graph, url };
        if binding.label.is_some() {
            graph.require_capability("task-list.label").await?;
        }
        let open = task_list::open_tasks(
            &workspaces,
            binding.q.as_deref(),
            binding.label.as_deref(),
            None,
            &reader,
        )
        .await?;
        if !open.unavailable_workspaces.is_empty() {
            return Err(unavailable());
        }
        let tasks = open.tasks.iter().map(|t| work::ListTask {
            record: &a.record,
            id: t.id,
            task_state: t.task_state.clone(),
        });
        let readiness = work::list_readiness(state, &r.pool, a.requested, tasks.collect()).await?;
        Ok(Self { open, readiness })
    }
    fn readiness(&self) -> std::collections::HashMap<Uuid, Value> {
        let all = self.readiness.iter();
        all.map(|(id, (r, _))| (*id, r.clone())).collect()
    }
    /// Per-state counts as decimal strings.
    fn counts(&self, filter: Option<&str>) -> Value {
        task_list::count(
            &self.open.tasks,
            &self.readiness(),
            self.open.complete,
            filter,
        )
        .to_json(|n| json!(n.to_string()))
    }
    /// Shows each open task row's state and short reason; a row that opened
    /// after the enumeration is assessed on its own.
    async fn show(
        mut self,
        state: &AppState,
        r: &ReadRuntime,
        a: &Access,
        rows: &mut [Value],
    ) -> Result<()> {
        let open_row = |row: &Value| {
            matches!(row["task_state"].as_str(), Some("active" | "draft")) && row["retired"] != true
        };
        let mut missing = Vec::new();
        for row in rows.iter().filter(|row| open_row(row)) {
            let id: Uuid = row["id"]
                .as_str()
                .and_then(|v| v.parse().ok())
                .ok_or_else(unavailable)?;
            if !self.readiness.contains_key(&id) {
                let task_state = row["task_state"].as_str().unwrap_or_default().to_owned();
                missing.push(work::ListTask {
                    record: &a.record,
                    id,
                    task_state,
                });
            }
        }
        if !missing.is_empty() {
            let found = work::list_readiness(state, &r.pool, a.requested, missing).await?;
            self.readiness.extend(found);
        }
        for row in rows.iter_mut().filter(|row| open_row(row)) {
            let id: Option<Uuid> = row["id"].as_str().and_then(|v| v.parse().ok());
            if let Some((readiness, _)) = id.and_then(|id| self.readiness.get(&id)) {
                show_state(row, readiness);
            }
        }
        Ok(())
    }
}

/// A list row's `state` and, when there is one, its short `reason`.
fn show_state(row: &mut Value, readiness: &Value) {
    use aq_human_work::list_states;
    if let Some(state) = list_states::state(readiness) {
        row["state"] = json!(state);
        if let Some(reason) = list_states::reason(readiness) {
            row["reason"] = reason;
        }
    }
}

/// A task page selected and ordered by the open tasks' readiness: `state`
/// keeps one state, `sort=readiness` orders ready, running, waiting, held,
/// draft, each most recently updated first.
async fn readiness_page(
    state: &AppState,
    r: &ReadRuntime,
    a: Access,
    page: Page,
    binding: cursor::Binding,
) -> Result<Json<Envelope>> {
    use aq_human_work::list_states::{self, Key};
    let after: Option<Key> = match &page.cursor {
        Some(token) => {
            let position = r.cursors.decode(token, &binding, stamp(state))?;
            Some(serde_json::from_str(&position).map_err(|_| conflict())?)
        }
        None => None,
    };
    let open = OpenTasks::read(state, r, &a, &binding).await?;
    // A state filter or order needs every open task.
    if !open.open.complete {
        return Err(unavailable());
    }
    let readiness = open.readiness();
    let entries = task_list::entries(&open.open.tasks, &readiness);
    let by_state = page.sort.as_deref() == Some("readiness");
    let filter = page.state.as_deref();
    let limit = usize::from(binding.limit);
    let (rows, next) = list_states::page(&entries, filter, by_state, after, limit);
    let w = binding.workspace;
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let raw = match &open.readiness[&row.id].1 {
            Some(node) => node.clone(),
            None => {
                let path = format!("/v1/workspaces/{w}/nodes/{}", row.id);
                runtime(state)?.human_get(&path, &[], 1_000_000).await?
            }
        };
        if raw["id"] != json!(row.id)
            || binding
                .label
                .as_deref()
                .is_some_and(|label| !carries_label(&raw, label))
        {
            return Err(unavailable());
        }
        let mut value = node(&raw, w, "task")?;
        crate::role_settings::show(&mut value, &raw, &a.record.binding.default_role);
        show_state(&mut value, &readiness[&row.id]);
        items.push(value);
    }
    let next = match next {
        Some(key) => {
            let position = serde_json::to_string(&key).map_err(|_| unavailable())?;
            Some(r.cursors.encode(&binding, &position, stamp(state))?)
        }
        None => None,
    };
    let ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
    let executions = work::executions(&r.pool, a.record.binding.project_id, &ids).await?;
    let data = json!({"items":items,"next_cursor":next,"executions":executions,
        "state_counts":open.counts(filter)});
    finish(state, r, a, data).await
}
/// Internal sanitized search adapter; retains the same owner and binding fences.
pub(crate) async fn search_display(
    state: &AppState,
    r: &ReadRuntime,
    actor: &User,
    project: Uuid,
    q: &str,
    kind: &str,
) -> Result<Value> {
    if !matches!(kind, "task" | "knowledge") {
        return Err(invalid());
    }
    let Json(envelope) = list(
        state,
        r,
        actor.clone(),
        project,
        Page {
            limit: Some(32),
            cursor: None,
            q: Some(q.into()),
            state: None,
            sort: None,
            label: None,
        },
        kind,
        // Search hits show no readiness, so they pay none of its reads.
        false,
    )
    .await?;
    Ok(envelope.data)
}
async fn tasks(
    State(s): State<AppState>,
    Extension(r): Extension<Arc<ReadRuntime>>,
    RequireOwner(u): RequireOwner,
    Path(p): Path<Uuid>,
    q: std::result::Result<Query<Page>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Envelope>> {
    let Query(q) = q.map_err(|_| invalid())?;
    list(&s, &r, u, p, q, "task", true).await
}
async fn knowledge(
    State(s): State<AppState>,
    Extension(r): Extension<Arc<ReadRuntime>>,
    RequireOwner(u): RequireOwner,
    Path(p): Path<Uuid>,
    q: std::result::Result<Query<Page>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Envelope>> {
    let Query(q) = q.map_err(|_| invalid())?;
    list(&s, &r, u, p, q, "knowledge", false).await
}
async fn detail(
    s: &AppState,
    r: &ReadRuntime,
    u: User,
    p: Uuid,
    id: Uuid,
    kind: &str,
    revision: Option<u64>,
) -> Result<Json<Envelope>> {
    if id.is_nil() || revision.is_some_and(|n| n == 0 || n > i64::MAX as u64) {
        return Err(invalid());
    }
    let a = access(s, r, u, p).await?;
    let w = a.record.binding.graph_workspace_id;
    let suffix = revision.map_or_else(String::new, |n| format!("/revisions/{n}"));
    let raw = runtime(s)?
        .human_get(
            &format!("/v1/workspaces/{w}/nodes/{id}{suffix}"),
            &[],
            1_000_000,
        )
        .await?;
    let raw = if revision.is_some() {
        if !contract::upstream_valid("RevisionSnapshot", &raw) {
            return Err(unavailable());
        }
        raw["node"].clone()
    } else {
        raw
    };
    if raw["id"] != json!(id) || revision.is_some_and(|n| raw["content_revision"] != n) {
        return Err(unavailable());
    }
    let mut projected = node(&raw, w, kind)?;
    if kind == "task" {
        crate::role_settings::show(&mut projected, &raw, &a.record.binding.default_role);
        if let Some(hold) = aq_machine_control::holds::current(&r.pool, p, id)
            .await
            .map_err(|_| unavailable())?
        {
            projected["admission_hold"] = hold.inspection();
        }
    }
    finish(s, r, a, projected).await
}
async fn task(
    State(s): State<AppState>,
    Extension(r): Extension<Arc<ReadRuntime>>,
    RequireOwner(u): RequireOwner,
    Path((p, id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Envelope>> {
    detail(&s, &r, u, p, id, "task", None).await
}
async fn document(
    State(s): State<AppState>,
    Extension(r): Extension<Arc<ReadRuntime>>,
    RequireOwner(u): RequireOwner,
    Path((p, id)): Path<(Uuid, Uuid)>,
    q: std::result::Result<Query<Revision>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Envelope>> {
    let Query(q) = q.map_err(|_| invalid())?;
    detail(&s, &r, u, p, id, "knowledge", q.revision).await
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct GraphPage {
    limit: Option<u16>,
}
/// Bounded Context read shared by the graph and Work projections: depth 1 in
/// both directions, or (the work view's ancestry check) `depth` levels incoming.
async fn context_at(s: &AppState, w: Uuid, id: Uuid, depth: u32, dir: &str) -> Result<Value> {
    let limit = crate::role_settings::graph_limits(s)
        .await
        .map_err(|_| unavailable())?
        .context_relationship_limit;
    let query = [("depth", depth.to_string()), ("limit", limit.to_string())]
        .into_iter()
        .chain([("max_bytes", "262144".into()), ("direction", dir.into())])
        .map(|(k, v)| (k.to_owned(), v))
        .collect::<Vec<_>>();
    let raw = runtime(s)?
        .human_get(
            &format!("/v1/workspaces/{w}/nodes/{id}/context"),
            &query,
            262144,
        )
        .await?;
    let same = |v: &Value| v["workspace_id"] == json!(w);
    let all = |k: &str| raw[k].as_array().into_iter().flatten().all(same);
    if !contract::upstream_valid("Context", &raw) || raw["node"]["id"] != json!(id) {
        return Err(unavailable());
    }
    if !all("nodes") || !all("edges") {
        return Err(unavailable());
    }
    Ok(raw)
}
pub(crate) async fn context(s: &AppState, w: Uuid, id: Uuid) -> Result<Value> {
    context_at(s, w, id, 1, "both").await
}

pub(crate) async fn decision_subject(
    state: &AppState,
    actor: User,
    scope: &aq_playbook_domain::Namespace,
    task: Option<Uuid>,
) -> Option<(Uuid, Option<Vec<Uuid>>)> {
    let task = task?;
    let runtime = ReadRuntime::new(state);
    let a = access(state, &runtime, actor, scope.project_id)
        .await
        .ok()?;
    let workspace = scope.workspace_id;
    if a.record.binding.graph_workspace_id != workspace || !a.record.binding.enabled {
        return None;
    }
    let raw = context(state, workspace, task).await.ok()?;
    node(&raw["node"], workspace, "task").ok()?;
    fence_records(&runtime, &a.actor, &[a.record]).await.ok()?;
    Some((
        task,
        aq_playbook_domain::host_operations::produced_knowledge(&raw, task),
    ))
}
/// Parent of `id` from a present `parent-child` edge.
fn parent(raw: &Value, w: Uuid, id: Uuid) -> Result<Value> {
    aq_human_work::parent(raw, id, |n, kind| node(n, w, kind).ok()).ok_or_else(unavailable)
}
async fn graph(
    State(s): State<AppState>,
    Extension(r): Extension<Arc<ReadRuntime>>,
    RequireOwner(u): RequireOwner,
    Path((p, id)): Path<(Uuid, Uuid)>,
    q: std::result::Result<Query<GraphPage>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Envelope>> {
    let Query(q) = q.map_err(|_| invalid())?;
    let configured = crate::role_settings::graph_limits(&s)
        .await
        .map_err(|_| unavailable())?
        .context_relationship_limit;
    let limit = q.limit.unwrap_or(configured);
    if id.is_nil() || !(1..=configured).contains(&limit) {
        return Err(invalid());
    }
    let a = access(&s, &r, u, p).await?;
    let w = a.record.binding.graph_workspace_id;
    let raw = context(&s, w, id).await?;
    let role =
        |p: &mut Value, n: &Value| crate::role_settings::show(p, n, &a.record.binding.default_role);
    let parent = parent(&raw, w, id)?;
    let data = aq_human_work::projection::neighborhood(
        &raw,
        aq_human_work::projection::Neighborhood {
            id,
            parent,
            limit,
            max_limit: configured,
        },
        |raw| {
            let mut value = node(raw, w, "task").ok()?;
            role(&mut value, raw);
            Some(value)
        },
    )
    .ok_or_else(unavailable)?;
    let mut data = data;
    // Cross-project prerequisites are not in the workspace Context.
    let cross = runtime(&s)?
        .cross_project_blockers((w, p, id), s.clock.as_ref())
        .await;
    match cross {
        Ok(edges) => {
            let edges: Vec<_> = edges.iter().map(|e| e.edge()).collect();
            data["cross_project_blockers"] = Value::Array(edges);
        }
        Err(e) => {
            tracing::warn!(task = %id, error = %e, "cross-project blockers unavailable");
            data["truncated"] = json!(true);
        }
    }
    finish(&s, &r, a, data).await
}
