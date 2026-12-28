//! Owner-started persistent sessions. Queue tasks and their authority are separate.
mod api;
pub use api::settings::ManualSlots;
mod attempt;
mod conversation;
mod diagnostics;
pub use diagnostics::checks as worker_checks;
pub use diagnostics::held_slot as held_slot_diagnostics;
pub use diagnostics::{
    CapabilitiesRefreshJob, WorkerJob, order_capabilities_refresh, order_worker_job,
};
mod history;
mod host;
pub mod intelligence;
pub mod logins;
mod management;
pub mod settings_backend;
mod stream;
pub mod terminal_stream;

mod supervisor;
mod terminal;
mod worker;
use axum::{
    Json,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc};
use tokio::sync::Mutex;
use uuid::Uuid;
#[derive(Clone, Default)]
pub struct Runtime(
    Arc<Mutex<BTreeMap<Uuid, terminal::Screen>>>,
    Arc<Mutex<BTreeMap<Uuid, terminal::Screen>>>,
    Arc<Mutex<BTreeMap<Uuid, terminal::Screen>>>,
    Arc<Mutex<BTreeMap<Uuid, terminal::Screen>>>,
);
/// What a live terminal stream is attached to. Each kind has its own screens.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Subject {
    /// A hand-started agent session.
    Manual,
    /// An owner shell on a worker host.
    HostShell,
    /// A queued attempt's session-host terminal on the node that runs it.
    Attempt,

    Supervisor,
}
impl Subject {
    fn fixed(self) -> bool {
        self == Self::Attempt || self.read_only()
    }
    fn read_only(self) -> bool {
        if self == Self::Supervisor {
            return true;
        }
        false
    }
}
pub type Auth =
    Arc<dyn Fn(HeaderMap) -> Pin<Box<dyn Future<Output = Result<Uuid>> + Send>> + Send + Sync>;
pub struct Authentication {
    pub owner: Auth,
    pub node: Auth,
}
pub type ComputeWitness = for<'a, 'c> fn(
    &'a mut sqlx::Transaction<'c, sqlx::Postgres>,
    Uuid,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;
pub type ProjectSources = BTreeMap<Uuid, Value>;
type LoadProjectSources =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<ProjectSources>> + Send>> + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
pub struct Error(pub StatusCode, pub &'static str);
impl Error {
    pub fn enrolled_worker_required() -> Self {
        Self(
            StatusCode::FORBIDDEN,
            "Manual sessions require an enrolled worker credential",
        )
    }
    pub fn from_response(response: Response) -> Self {
        Self(response.status(), "Manual session access refused")
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(json!({"error":"manual_session_refused","message":self.1})),
        )
            .into_response()
    }
}
impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self(
            StatusCode::SERVICE_UNAVAILABLE,
            "Session storage is temporarily unavailable",
        )
    }
}
fn bad(s: &'static str) -> Error {
    Error(StatusCode::BAD_REQUEST, s)
}
fn conflict(s: &'static str) -> Error {
    Error(StatusCode::CONFLICT, s)
}
fn missing() -> Error {
    Error(StatusCode::NOT_FOUND, "Session or worker not found")
}
fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
#[derive(Clone)]
pub struct Service {
    pub pool: PgPool,
    pub owner: Auth,
    pub node: Auth,
    /// Only explicitly configured project source policies may be launched.
    pub sources: Arc<ProjectSources>,
    load_project_sources: Option<LoadProjectSources>,
    runtime: Runtime,
    subject: Subject,
    origin: Option<(String, bool)>,
    login_materials: Option<logins::Materials>,
    compute_witness: Option<ComputeWitness>,
    acting_supervisor: Option<ActingSupervisor>,
}
/// The supervisor a bridged owner request runs for: its actor and, for a
/// project supervisor, its project. `None` when the owner calls directly.
pub type ActingSupervisor = Arc<dyn Fn() -> Option<(Uuid, Option<Uuid>)> + Send + Sync>;
impl Service {
    pub fn new(
        pool: PgPool,
        Authentication { owner, node }: Authentication,
        sources: ProjectSources,
        runtime: Runtime,
    ) -> Self {
        Self {
            pool,
            owner,
            node,
            sources: Arc::new(sources),
            load_project_sources: None,
            runtime,
            subject: Subject::Manual,
            origin: None,
            login_materials: None,
            compute_witness: None,
            acting_supervisor: None,
        }
    }
    pub fn acting_supervisor(mut self, acting: ActingSupervisor) -> Self {
        self.acting_supervisor = Some(acting);
        self
    }
    fn supervisor(&self) -> Option<(Uuid, Option<Uuid>)> {
        self.acting_supervisor.as_ref().and_then(|acting| acting())
    }
    pub fn load_project_sources(mut self, load: LoadProjectSources) -> Self {
        self.load_project_sources = Some(load);
        self
    }
    async fn project_sources(&self) -> Result<Arc<ProjectSources>> {
        if let Some(load) = &self.load_project_sources {
            return Ok(Arc::new(load().await?));
        }
        Ok(self.sources.clone())
    }
    pub fn compute_witness(mut self, witness: ComputeWitness) -> Self {
        self.compute_witness = Some(witness);
        self
    }
    pub fn login_materials(mut self, material: logins::Materials) -> Self {
        self.login_materials = Some(material);
        self
    }
    pub fn browser_origin(mut self, origin: String, development: bool) -> Self {
        self.origin = Some((origin, development));
        self
    }
    /// Separate screens and producer authority from enrolled worker terminals.
    pub fn supervisor_routes<S: Clone + Send + Sync + 'static>(
        &self,
        producer: Auth,
    ) -> (axum::Router<S>, axum::Router<S>) {
        let mut service = self.clone();
        service.runtime.0 = self.runtime.3.clone();
        service.subject = Subject::Supervisor;
        service.node = producer;
        (
            supervisor::human_routes().with_state(service.clone()),
            supervisor::producer_routes().with_state(service),
        )
    }
    fn host_service(&self) -> Self {
        let mut service = self.clone();
        service.runtime.0 = self.runtime.1.clone();
        service.subject = Subject::HostShell;
        service
    }
    fn attempt_service(&self) -> Self {
        let mut service = self.clone();
        service.runtime.0 = self.runtime.2.clone();
        service.subject = Subject::Attempt;
        service
    }
    pub fn human_routes<S: Clone + Send + Sync + 'static>(&self) -> axum::Router<S> {
        api::routes()
            .merge(history::human_routes())
            .merge(conversation::human_routes())
            .merge(management::routes())
            .merge(logins::human_routes())
            .merge(diagnostics::human_routes())
            .merge(stream::human_routes())
            .with_state(self.clone())
            .merge(host::human_routes().with_state(self.host_service()))
            .merge(attempt::human_routes().with_state(self.attempt_service()))
    }
    pub fn worker_routes<S: Clone + Send + Sync + 'static>(&self) -> axum::Router<S> {
        worker::routes()
            .merge(conversation::worker_routes())
            .merge(stream::worker_routes())
            .merge(logins::worker_routes())
            .merge(diagnostics::worker_routes())
            .with_state(self.clone())
            .merge(host::worker_routes().with_state(self.host_service()))
            .merge(attempt::worker_routes().with_state(self.attempt_service()))
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Session {
    pub id: Uuid,
    pub node_id: Uuid,
    pub project_id: Uuid,
    pub spec: Value,
    pub status: String,
    pub stage: String,
    pub desired_running: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub worker_seen_at_ms: Option<i64>,
}
async fn session(s: &Service, id: Uuid) -> Result<Session> {
    let v:Option<Value>=sqlx::query_scalar("SELECT to_jsonb(m) - 'actor_id' - 'stopped_at_ms' FROM manual_agent_sessions m WHERE id=$1").bind(id).fetch_optional(&s.pool).await?;
    serde_json::from_value(v.ok_or_else(missing)?).map_err(|_| bad("Invalid retained session"))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Operation {
    operation_id: Uuid,
}
fn valid_id(id: Uuid) -> Result<()> {
    if id.is_nil() {
        Err(bad("Operation identity is required"))
    } else {
        Ok(())
    }
}

/// Manual launch sources come only from enabled installed project policies.
pub fn configured_sources<T: Serialize>(config: Option<&T>) -> BTreeMap<Uuid, Value> {
    config
        .and_then(|v| serde_json::to_value(v).ok())
        .and_then(|v| v["projects"].as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p["enabled"] == true)
        .filter_map(|p| {
            Some((
                serde_json::from_value(p["project_id"].clone()).ok()?,
                p.get("source")?.clone(),
            ))
        })
        .collect()
}

async fn terminal_subject(s: &Service, id: Uuid) -> Result<(Uuid, bool)> {
    match s.subject {
        Subject::HostShell => host::subject(s, id).await,
        Subject::Attempt => attempt::subject(s, id).await,

        Subject::Supervisor => supervisor::subject(s, id).await,
        Subject::Manual => {
            let v = session(s, id).await?;
            Ok((v.node_id, terminal::live(&v)))
        }
    }
}
