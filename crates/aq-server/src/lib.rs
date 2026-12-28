pub mod admin_api;
pub mod admission;
pub mod agent_access;
pub mod authz;
pub mod checkpoint_feedback;
pub mod commands;
pub mod config;
pub mod dashboard_api;
pub mod dashboard_assets;
pub mod delegated_permits;
pub mod disk_reclaim;
mod host_exec;
mod plugin_assets;
mod scheduling_diagnostics;
mod task_workspace_resume;
pub use aq_delivery as delivery;
#[cfg(feature = "project_environments")]
mod environment_settings;
pub mod error;
pub mod execution;
pub mod execution_permits;
pub mod hibernation;
pub mod hold_ends;
pub mod identity;
pub mod intelligence;
mod internal_work;
mod playbook_authoring;
pub use internal_work::InternalWork;
pub mod lifecycle_artifacts;
pub mod machine_actions;
pub mod machine_api;
pub mod machine_cli;
mod manual_agents;
pub mod node_storage;
pub mod notifications;
pub mod observations;
mod owner_gates;
pub mod panic_guard;

mod capability_refresh;
mod credential_reload;
mod delivery_holds;
pub mod platform_diagnostics;
pub mod playbooks;
#[cfg(feature = "project_environments")]
mod prebuilt_environments;
pub mod profiled_execution;
pub mod project_bindings;
pub mod protected_storage;
pub mod provider_accounts;
#[cfg(feature = "provider_records")]
pub mod provider_records;
mod pull_request_interventions;
pub use aq_human_http::read_gate;
pub mod milestones;
pub mod readiness;
mod recovery_repairs;
pub mod repository_onboarding;
pub mod repository_seeds;
#[cfg(feature = "research_loops")]
pub mod research;
pub mod result_media;
pub mod results_feedback;
pub mod reviews;
mod role_settings;
mod route_refusals;
pub mod routing;
pub mod row_retention;
pub mod server_control;
pub mod session_access;
mod settings_commands;
pub mod source_retention;
pub mod stall;
pub mod store;
mod swarm_settings;
mod task_workspace_delivery;
pub mod terminal;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod tokens;
pub mod updates;
pub mod worker_api;
use crate::config::Config;
use crate::identity::IdentityVerifier;
use crate::store::Store;
use aq_protocol::{SUPPORTED_WORKER_PROTOCOLS, VersionInfo};
use axum::extract::Request;
use axum::http::StatusCode;
use axum::http::{HeaderValue, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::IntoResponse;
use axum::response::Response;
use axum::{Json, Router, routing::get};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;

// Generated from the sorted SQL directory; adding a migration needs no registry edit.
mod migration_catalog {
    include!(concat!(env!("OUT_DIR"), "/migration_catalog.rs"));
}
/// Database format and readable prefixes, derived from the migration catalog.
/// Every migration changes the format so updater rollback restores its backup.
pub use aq_human_work::task_git_author;
pub use migration_catalog::{READABLE_STATE_FORMATS, STATE_FORMAT_VERSION};
/// Versions that may be upgraded to this release.
pub const UPGRADE_FROM: &str = ">=0.1.0";

pub fn version_info() -> VersionInfo {
    VersionInfo {
        server_version: env!("CARGO_PKG_VERSION").to_string(),
        source_revision: option_env!("AQ_SOURCE_REVISION")
            .unwrap_or("dev")
            .to_string(),
        protocol_min: SUPPORTED_WORKER_PROTOCOLS.0,
        protocol_max: SUPPORTED_WORKER_PROTOCOLS.1,
        state_format_version: STATE_FORMAT_VERSION,
    }
}

async fn healthz() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

/// Source of "now". Every expiry and offline computation reads this so tests
/// can use a fixed clock.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(Utc::now)
}

#[derive(Clone)]
pub struct AppState {
    pub agent_access: Option<Arc<agent_access::Runtime>>,
    pub source_retention: Option<Arc<source_retention::Runtime>>,
    pub config: Arc<Config>,
    pub store: Store,
    pub identity: Arc<dyn IdentityVerifier>,
    pub clock: Clock,
    pub internal_work: InternalWork,
}

#[cfg(feature = "provider_records")]
fn provider_record_routes() -> Router<AppState> {
    provider_records::routes()
}
#[cfg(not(feature = "provider_records"))]
fn provider_record_routes() -> Router<AppState> {
    Router::new()
}

impl AppState {
    /// The live intelligence registry: the startup configuration and, with
    /// `provider_records`, what is generated from the stored records.
    pub fn intelligence(&self) -> Option<Arc<intelligence::config::LoadedRegistry>> {
        #[cfg(feature = "provider_records")]
        if let Some(registry) =
            (self.config.provider_records.get()).and_then(|s| s.registry.clone())
        {
            return Some(registry);
        }
        self.config.intelligence.clone()
    }
    /// The D1 delivery service over the configured aq-git socket, if source
    /// retention (which owns that socket) is configured.
    pub fn delivery(&self) -> Option<delivery::DeliveryService> {
        self.source_retention
            .as_ref()
            .map(|r| delivery::DeliveryService::new(self.store.pool.clone(), &r.config.git_socket))
    }
    pub(crate) fn terminal_read_view(&self) -> Self {
        Self {
            store: self.store.terminal_read_view(),
            ..self.clone()
        }
    }
    pub(crate) fn terminal_upload_view(&self) -> Self {
        Self {
            store: self.store.terminal_upload_view(),
            ..self.clone()
        }
    }
    pub(crate) fn terminal_view(&self) -> Self {
        Self {
            store: self.store.terminal_view(),
            ..self.clone()
        }
    }
    pub(crate) fn presence_view(&self) -> Self {
        Self {
            store: self.store.presence_view(),
            ..self.clone()
        }
    }
    pub(crate) fn renewal_view(&self) -> Self {
        Self {
            store: self.store.renewal_view(),
            ..self.clone()
        }
    }
    pub(crate) fn control_view(&self) -> Self {
        Self {
            store: self.store.control_view(),
            ..self.clone()
        }
    }
}

async fn harden(req: Request, next: Next) -> Response {
    let api = req.uri().path() == "/api" || req.uri().path().starts_with("/api/");
    let mut resp = aq_request_site::record(req, next).await; // for the refusal log
    let resp_status = resp.status();
    let success = resp_status.is_success();
    let h = resp.headers_mut();
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    let cache = h.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok());
    let cacheable_asset = !api
        && (success || resp_status == StatusCode::NOT_MODIFIED)
        && matches!(
            cache,
            Some("no-cache" | "private, max-age=31536000, immutable")
        );
    if cache != Some("private, no-store") && !cacheable_asset {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    resp
}

pub(crate) async fn not_found(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: Request,
) -> Response {
    match dashboard_assets::browser_not_found(state, request).await {
        Some(index) => index,
        None => error::AppError::NotFound("no such route".into()).into_response(),
    }
}

async fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        Json(aq_protocol::ApiError {
            error: "method_not_allowed".into(),
            message: "method not allowed for this route".into(),
        }),
    )
        .into_response()
}

/// Human routes plus `/healthz`. Worker routes are not mounted here.
///
/// `csrf_guard` is layered over the whole merged router (fallbacks included),
/// so it covers every admin route regardless of declaration order. A POST to
/// an unmatched path therefore gets 403 `csrf_rejected` unless it carries
/// the CSRF header.
pub fn build_admin_router(state: AppState) -> Router {
    build_admin_router_with_playbooks(state, None)
}
/// Explicit optional runtime injection. Default construction mounts no playbook
/// routes; injected routes share existing owner auth/CSRF/maintenance layers.
pub fn build_admin_router_with_playbooks(
    state: AppState,
    playbooks: Option<Arc<playbooks::driver::Driver>>,
) -> Router {
    build_admin_router_with_policy_owners(state, playbooks, None)
}
/// Explicit configured owner injection; default constructors mount no review
/// endpoints. All injected owners share existing auth/CSRF/maintenance layers.
pub fn build_admin_router_with_policy_owners(
    state: AppState,
    playbooks: Option<Arc<playbooks::driver::Driver>>,
    reviews: Option<Arc<reviews::Service>>,
) -> Router {
    build_admin_router_with_optional_dashboard(state, playbooks, reviews, None)
}
/// Explicit test/embedding injection. The machine router never receives assets.
pub fn build_admin_router_with_dashboard(
    state: AppState,
    dashboard: Arc<dashboard_assets::DashboardAssets>,
) -> Router {
    build_admin_router_with_optional_dashboard(state, None, None, Some(dashboard))
}
/// Explicit embedding of configured policy owners and a verified static bundle.
/// Uses the same human authorization, capability, CSRF and maintenance layers.
pub fn build_admin_router_with_dashboard_and_policy_owners(
    state: AppState,
    playbooks: Option<Arc<playbooks::driver::Driver>>,
    reviews: Option<Arc<reviews::Service>>,
    dashboard: Arc<dashboard_assets::DashboardAssets>,
) -> Router {
    build_admin_router_with_optional_dashboard(state, playbooks, reviews, Some(dashboard))
}
fn build_admin_router_with_optional_dashboard(
    state: AppState,
    playbooks: Option<Arc<playbooks::driver::Driver>>,
    reviews: Option<Arc<reviews::Service>>,
    dashboard: Option<Arc<dashboard_assets::DashboardAssets>>,
) -> Router {
    build_admin_router_with_optional_owners(state, playbooks, reviews, dashboard, None)
}
/// Explicit configured media injection alongside the existing human owners.
/// Default constructors expose typed upload refusals without a media store.
pub fn build_admin_router_with_optional_owners(
    state: AppState,
    playbooks: Option<Arc<playbooks::driver::Driver>>,
    reviews: Option<Arc<reviews::Service>>,
    dashboard: Option<Arc<dashboard_assets::DashboardAssets>>,
    media: Option<Arc<result_media::runtime::Runtime>>,
) -> Router {
    let reviews = reviews.or_else(|| {
        state
            .config
            .reviews
            .as_ref()
            .map(|keys| Arc::new(reviews::Service::new(state.clone(), keys.clone())))
    });
    let mounted = mounted_owners(&playbooks, &reviews, &media);
    let policy_routes = playbooks
        .clone()
        .map(playbooks::api::routes)
        .unwrap_or_else(playbooks::api::unmounted_routes);
    let review_routes = reviews
        .clone()
        .map(reviews::admin_routes)
        .unwrap_or_default();
    let media_routes = media
        .map(result_media::api::routes)
        .unwrap_or_else(|| result_media::api::unavailable_routes(false));

    let plugin_routes = plugin_assets::routes(plugin_assets::startup(
        &state.config,
        state.config.playbooks.as_ref().map(|config| config.profile),
    ));
    let supervisor_terminals = manual_agents::supervisor_terminals(&state).0;

    let app = Router::new()
        .merge(supervisor_terminals)
        .merge(plugin_routes)
        .merge(
            dashboard
                .as_ref()
                .map(|a| dashboard_assets::routes(a.clone()))
                .unwrap_or_default(),
        )
        .merge(policy_routes)
        .merge(review_routes)
        .merge(media_routes)
        .merge(admin_api::admin_routes())
        .merge(
            dashboard_api::routes_with_reviews(state.clone(), reviews, playbooks.clone())
                .layer(axum::Extension(playbooks)),
        )
        .merge(agent_access::human::routes(&state))
        .merge(agent_access::supervisor_conversation::routes(&state))
        .merge(manual_agents::supervisor_controls(&state))
        .merge(profiled_execution::disposition::routes(state.clone()))
        .merge(results_feedback::routes())
        .merge(provider_accounts::routes())
        .merge(machine_cli::routes())
        .merge(credential_reload::routes())
        .merge(capability_refresh::routes())
        .merge(provider_record_routes())
        .merge(pull_request_interventions::routes())
        .merge(delivery_holds::routes())
        .merge(notifications::api::routes(state.clone()))
        .merge(observations::api::admin_routes(state.clone()))
        .merge(terminal::api::human_routes(state.clone()))
        .merge(manual_agents::service(&state).human_routes())
        .merge(routing::settings_routes())
        .merge(internal_work::admin_routes())
        .merge(playbook_authoring::admin_routes())
        .merge(dashboard_api::performance::settings_routes())
        .merge(swarm_settings::routes())
        .merge(role_settings::admin_routes())
        .merge(settings_commands::admin_routes())
        .merge(project_bindings::admin_routes())
        .merge(task_workspace_delivery_admin_routes())
        .merge(repository_onboarding::admin_routes())
        .merge(intelligence::admin_routes())
        .merge(agent_access::admin_routes(state.clone()))
        .merge(hibernation::admin_routes())
        .merge(source_retention::admin_routes())
        .merge({
            #[cfg(feature = "project_environments")]
            let routes = prebuilt_environments::routes();
            #[cfg(not(feature = "project_environments"))]
            let routes = Router::new();
            routes
        })
        .merge(profiled_execution::source_exports::orphans::routes())
        .merge(profiled_execution::source_exports::pressure::routes())
        .merge(execution::api::admin_routes(state.clone()))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readiness::readyz))
        .route("/dependency-readyz", get(readiness::dependency_readyz))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(from_fn_with_state(
            state.clone(),
            updates::admin_maintenance_gate,
        ))
        .layer(from_fn_with_state(state.clone(), authz::csrf_guard))
        .layer(from_fn_with_state(
            state.store.admission.clone(),
            admission::gate,
        ))
        .layer(from_fn(dashboard_api::errors::normalize_errors))
        .layer(from_fn(harden))
        .layer(axum::Extension(mounted));
    let app = if let Some(dashboard) = dashboard {
        app.layer(axum::Extension(dashboard))
    } else {
        app
    };
    panic_guard::catch_panics(commands::mount(
        app.with_state(state.clone()),
        state,
        commands::Listener::Admin,
    ))
}

fn mounted_owners(
    playbooks: &Option<Arc<playbooks::driver::Driver>>,
    reviews: &Option<Arc<reviews::Service>>,
    media: &Option<Arc<result_media::runtime::Runtime>>,
) -> dashboard_api::MountedOwners {
    dashboard_api::MountedOwners {
        graph: true,
        session_usage: true,
        session_events: true,
        results: true,
        media_read: media.as_ref().is_some_and(|r| r.read_enabled()),
        media_upload: media.as_ref().is_some_and(|r| r.uploads_enabled()),
        notifications: true,
        supervisor_conversation: true,
        reviews: reviews.is_some(),
        waits: true,
        session_operations: true,
        questions: true,
        playbook_loaded_definitions: playbooks
            .as_ref()
            .is_some_and(|driver| driver.loaded_definitions_available()),
        playbook_catalog: playbooks.as_ref().map(|driver| driver.catalog_support()),
        playbook_owner: playbooks
            .as_ref()
            .map(|d| d.service.namespace.owner_user_id),
        playbook_decisions: playbooks
            .as_ref()
            .is_some_and(|d| d.service.profile.is_host2()),
    }
}

/// Machine routes plus `/healthz`. No human routes are mounted here.
pub fn build_worker_router(state: AppState) -> Router {
    build_worker_router_inner(state, None, None)
}
/// Machine routes plus the owner bridge, which forwards to `owner_app`.
pub fn build_worker_router_with_owner_app(state: AppState, owner_app: Router) -> Router {
    build_worker_router_inner(state, None, Some(owner_app))
}
/// Candidate recovery owner is absent unless a trusted caller explicitly
/// installs and injects a historical verifier policy. This is not activation
/// of any worker proof producer or of settlement/release.
pub fn build_worker_router_with_closure_policy(
    state: AppState,
    policy: Arc<profiled_execution::closure::policy::InstalledPolicy>,
) -> Router {
    build_worker_router_inner(state, Some(policy), None)
}
fn task_workspace_delivery_admin_routes() -> Router<AppState> {
    task_workspace_delivery::admin_routes()
}

fn build_worker_router_inner(
    state: AppState,
    policy: Option<Arc<profiled_execution::closure::policy::InstalledPolicy>>,
    owner_app: Option<Router>,
) -> Router {
    let closure = match policy {
        Some(policy) => profiled_execution::closure::api::routes(state.clone(), policy),
        None => Router::new(),
    };
    let closure = closure
        .merge(profiled_execution::git_grant::routes(state.clone()))
        .merge(task_workspace_delivery::worker_routes());
    #[cfg(feature = "research_loops")]
    let closure = closure.merge(profiled_execution::project_execution::machine_routes());
    #[cfg(feature = "project_environments")]
    let closure = closure.merge(aq_environments::worker::routes_with_worker_state(
        state.control_view(),
    ));

    let supervisor_terminals = manual_agents::supervisor_terminals(&state).1;
    #[cfg(feature = "scoped_playbooks")]
    let closure = closure.merge(playbooks::agent_runs::routes());

    let router = Router::new()
        .merge(supervisor_terminals)
        .merge(closure)
        .merge(worker_api::worker_routes(state.clone()))
        .merge(delegated_permits::incarnation::routes(state.clone()))
        .merge(profiled_execution::api::routes(state.clone()))
        .merge(profiled_execution::control_api::routes(state.clone()))
        .merge(profiled_execution::accepted_preparation::routes(
            state.clone(),
        ))
        .merge(profiled_execution::phase_execution::transport::routes(
            state.clone(),
        ))
        .merge(profiled_execution::reconciliation::routes(state.clone()))
        .merge(profiled_execution::renewal::routes(state.clone()))
        .merge(profiled_execution::presence::routes(state.clone()))
        .merge(profiled_execution::producer::api::routes(state.clone()))
        .merge(profiled_execution::phase_terminal::routes::routes(
            state.clone(),
        ))
        .merge(profiled_execution::started::routes(state.clone()))
        .merge(profiled_execution::stopped::routes(state.clone()))
        .merge(profiled_execution::disposition::source_loss::routes(
            state.clone(),
        ))
        .merge(profiled_execution::no_grant::routes(state.clone()))
        .merge(profiled_execution::terminal_retention::routes(
            state.clone(),
        ))
        .merge(profiled_execution::results::routes(state.clone()))
        .merge(profiled_execution::material_api::routes(state.clone()))
        .merge(profiled_execution::login_refresh::api::routes(
            state.clone(),
        ))
        .merge(profiled_execution::artifact_api::routes(state.clone()))
        .merge(profiled_execution::source_api::routes(state.clone()))
        .merge(node_storage::routes(state.clone()))
        .merge(repository_seeds::routes(state.clone()))
        .merge(disk_reclaim::routes(state.clone()))
        .merge(observations::api::routes(state.clone()))
        .merge(observations::api::transport_routes(state.clone()))
        .merge(intelligence::worker_routes())
        .merge(agent_access::machine_routes(state.clone()))
        .merge(hibernation::routes(state.clone()))
        .merge(agent_access::supervisor_conversation::supervisor_routes(
            &state,
        ))
        .merge(agent_access::human::enqueue::supervisor::routes())
        .merge(settings_commands::machine_routes())
        .merge(manual_agents::supervisor_nests(&state, owner_app))
        .merge(source_retention::machine_routes(state.clone()))
        .merge(lifecycle_artifacts::routes(state.clone()))
        .merge(execution_permits::routes(state.clone()))
        .merge(execution::api::worker_routes(state.clone()))
        .merge(terminal::api::worker_routes(state.clone()))
        .merge(manual_agents::service(&state).worker_routes())
        .merge(manual_agents::session_login_routes(state.clone()))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readiness::readyz))
        .route("/dependency-readyz", get(readiness::dependency_readyz))
        .fallback(route_refusals::worker_fallback)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(from_fn_with_state(
            state.clone(),
            updates::worker_maintenance_gate,
        ))
        .layer(from_fn_with_state(
            state.store.admission.clone(),
            admission::gate,
        ))
        .layer(from_fn(harden))
        .with_state(state.clone());
    panic_guard::catch_panics(commands::mount(router, state, commands::Listener::Machine))
}

/// Serves both routers until `shutdown` resolves, then drains gracefully.
pub async fn run_with_listeners(
    state: AppState,
    admin: tokio::net::TcpListener,
    worker: tokio::net::TcpListener,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    run_with_listeners_and_dashboard(state, admin, worker, shutdown, None).await
}
async fn run_with_listeners_and_dashboard(
    mut state: AppState,
    admin: tokio::net::TcpListener,
    worker: tokio::net::TcpListener,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    dashboard: Option<Arc<dashboard_assets::DashboardAssets>>,
) -> anyhow::Result<()> {
    profiled_execution::policies::install(&state)
        .await
        .map_err(|error| anyhow::anyhow!("profiled policy installation failed: {error:?}"))?;
    role_settings::install(&state)
        .await
        .map_err(|error| anyhow::anyhow!("roles and profiles installation failed: {error:?}"))?;
    if state.config.terminals.is_some() {
        terminal::persistence::install(&state)
            .await
            .map_err(|_| anyhow::anyhow!("terminal runtime installation failed"))?;
    }
    // Fixes the boot id and time that `/api/status` reports.
    server_control::boot();
    let notification_dispatcher = uuid::Uuid::new_v4();
    notifications::api::service(&state)
        .install(notification_dispatcher)
        .await?;
    let (tx, rx) = tokio::sync::watch::channel(false);
    state.store.scheduling_diagnostics = scheduling_diagnostics::start(&state.store.pool);
    dashboard_api::performance::capacity::spawn(state.clone(), rx.clone());
    let media_runtime = match &state.config.result_media {
        Some(settings) => {
            Some(result_media::runtime::Runtime::start(state.clone(), settings).await?)
        }
        None => None,
    };
    // A failed engine open does not stop the server (see `open_later`).
    let policy_slot = playbooks::runtime::Slot::default();
    let mut unopened = None;
    if let Some(config) = state.config.playbooks.as_ref() {
        match playbooks::runtime::Runtime::start(&state, config.clone()).await {
            Ok(mut runtime) => {
                runtime.watch_shutdown(rx.clone());
                *policy_slot.lock().await = Some(runtime);
            }
            Err(error) => unopened = Some((config.clone(), error)),
        }
    }

    let notification_task = tokio::spawn(notifications::runtime::run(
        state.clone(),
        notification_dispatcher,
        rx.clone(),
    ));
    tokio::spawn(owner_gates::discord::run(state.clone(), rx.clone()));
    let terminal_task = tokio::spawn(terminal::runtime::run(state.clone(), rx.clone()));
    tokio::spawn(aq_machine_control::connections::watch(
        state.store.control_view().pool,
        rx.clone(),
    ));
    let retention_task = tokio::spawn(row_retention::run(state.clone(), rx.clone()));
    // Keeps the Results feed's Graph task projection and highlight cards current.
    tokio::spawn(results_feedback::highlights::run(state.clone(), rx.clone()));
    tokio::spawn(aq_machine_control::warn_widened_bindings(
        state.store.pool.clone(),
    ));
    let server_control_task = tokio::spawn(server_control::run(state.clone(), rx.clone()));
    let waits_task = tokio::spawn(agent_access::waits::run(state.clone(), rx.clone()));
    let wakes_task = tokio::spawn(agent_access::wakes::run(state.clone(), rx.clone()));
    // Delivers checkpoint feedback a restart left queued, then keeps the queue drained.
    let checkpoint_feedback_task =
        tokio::spawn(checkpoint_feedback::run(state.clone(), rx.clone()));
    let expiry_task = tokio::spawn(profiled_execution::expiry::run(state.clone(), rx.clone()));
    let source_gc_task = tokio::spawn(source_retention::gc::run(state.clone(), rx.clone()));
    tokio::spawn(source_retention::admission::run(state.clone(), rx.clone()));
    let login_sync_task = tokio::spawn(credential_reload::run(state.clone(), rx.clone()));
    tokio::spawn(aq_delivery::repository_onboarding::app::rotate(
        state.store.pool.clone(),
        state.config.onboarding.clone(),
        state
            .config
            .delivery
            .as_ref()
            .and_then(|d| d.github.clone()),
        rx.clone(),
    ));
    tokio::spawn(profiled_execution::source::follow_main(
        state.clone(),
        rx.clone(),
    ));
    let stall_task = tokio::spawn(stall::runtime::run(state.clone(), rx.clone()));
    let internal_work_task = tokio::spawn(state.internal_work.clone().serve(rx.clone()));
    if let Err(error) = routing::ensure_source(&state.store.pool).await {
        tracing::warn!(?error, "the routing source record was not written");
    }
    let authoring_task = tokio::spawn(aq_playbook_authoring::serve(state.clone(), rx.clone()));
    tokio::spawn(async move {
        shutdown.await;
        let _ = tx.send(true);
    });
    let wait = |mut rx: tokio::sync::watch::Receiver<bool>| async move {
        let _ = rx.wait_for(|stop| *stop).await;
    };
    let build = {
        let (state, media) = (state.clone(), media_runtime.clone());
        move |runtime: Option<&playbooks::runtime::Runtime>| {
            build_admin_router_with_optional_owners(
                state.clone(),
                runtime.map(|r| r.driver.clone()),
                runtime.map(|r| r.reviews.clone()),
                dashboard.clone(),
                media.clone(),
            )
        }
    };
    let admin_app = match unopened {
        None => build(policy_slot.lock().await.as_ref()),
        Some(failed) => playbooks::runtime::DeferredMount {
            slot: policy_slot.clone(),
            stop: rx.clone(),
        }
        .open_later(state.clone(), failed, build),
    };
    let followthrough_task = tokio::spawn(stall::followthrough::run(
        state.clone(),
        admin_app.clone(),
        rx.clone(),
    ));
    let worker_app = build_worker_router_inner(state, None, Some(admin_app.clone()));
    let serving = tokio::try_join!(
        async {
            axum::serve(
                admin,
                admin_app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(wait(rx.clone()))
            .await
        },
        async {
            axum::serve(
                worker,
                worker_app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(wait(rx.clone()))
            .await
        },
    );
    retention_task.abort();
    let _ = retention_task.await;
    server_control_task.abort();
    let _ = server_control_task.await;
    waits_task.abort();
    let _ = waits_task.await;
    wakes_task.abort();
    let _ = wakes_task.await;
    checkpoint_feedback_task.abort();
    let _ = checkpoint_feedback_task.await;
    terminal_task.abort();
    let _ = terminal_task.await;
    notification_task.abort();
    let _ = notification_task.await;
    source_gc_task.abort();
    let _ = source_gc_task.await;
    login_sync_task.abort();
    let _ = login_sync_task.await;
    expiry_task.abort();
    let _ = expiry_task.await;
    followthrough_task.abort();
    let _ = followthrough_task.await;
    stall_task.abort();
    let _ = stall_task.await;
    internal_work_task.abort();
    let _ = internal_work_task.await;
    authoring_task.abort();
    let _ = authoring_task.await;
    let policy_shutdown = match policy_slot.lock().await.take() {
        Some(runtime) => runtime.shutdown().await,
        None => Ok(()),
    };
    let media_shutdown = match media_runtime {
        Some(runtime) => runtime.shutdown().await.map_err(anyhow::Error::from),
        None => Ok(()),
    };
    serving?;
    policy_shutdown?;
    media_shutdown?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
    tracing::info!("shutdown signal received");
}

/// Builds the runtime state shared by `serve` and one-shot owner commands.
pub async fn build_state(
    config: Config,
    store: Store,
    http: reqwest::Client,
) -> anyhow::Result<AppState> {
    #[cfg(feature = "provider_records")]
    let config = provider_records::initialize(config, &store).await?;
    assemble_state(config, store, http, false).await
}

/// Builds state for a one-shot observation report on a read-only Store.
pub async fn build_state_read_only(
    config: Config,
    store: Store,
    http: reqwest::Client,
) -> anyhow::Result<AppState> {
    #[cfg(feature = "provider_records")]
    let config = provider_records::initialize_read_only(config, &store).await?;
    assemble_state(config, store, http, true).await
}

async fn assemble_state(
    config: Config,
    store: Store,
    http: reqwest::Client,
    read_only: bool,
) -> anyhow::Result<AppState> {
    let agent_access = match config.agent_access.as_ref().filter(|_| !read_only) {
        Some(settings) => Some(Arc::new(agent_access::Runtime::new(settings).await?)),
        None => None,
    };
    let source_retention = match config.source_retention.as_ref().filter(|_| !read_only) {
        Some(settings) => Some(Arc::new(source_retention::Runtime::new(settings.clone())?)),
        None => None,
    };
    let clock = system_clock();
    #[cfg(not(feature = "provider_records"))]
    let registry = config.intelligence.clone();
    #[cfg(feature = "provider_records")]
    let registry = config
        .provider_records
        .get()
        .and_then(|snapshot| snapshot.registry.clone());
    let internal_work = InternalWork::new(
        store.pool.clone(),
        clock.clone(),
        config.internal_work.as_ref(),
        registry,
    )?;
    Ok(AppState {
        agent_access,
        source_retention,
        identity: identity::verifier_from_config(&config.auth, http),
        config: Arc::new(config),
        store,
        clock,
        internal_work,
    })
}

/// Binds both listeners and serves until SIGTERM or ctrl-c.
pub async fn run(config: Config, store: Store) -> anyhow::Result<()> {
    let dashboard = std::env::var_os("AQ_DASHBOARD_DIR")
        .map(|path| {
            dashboard_assets::DashboardAssets::load(std::path::Path::new(&path)).map(Arc::new)
        })
        .transpose()?;
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let admin = tokio::net::TcpListener::bind(config.server.admin_bind).await?;
    let worker = tokio::net::TcpListener::bind(config.server.worker_bind).await?;
    let state = build_state(config, store, http).await?;
    tracing::info!(admin = %admin.local_addr()?, worker = %worker.local_addr()?, "listening");
    run_with_listeners_and_dashboard(state, admin, worker, shutdown_signal(), dashboard).await
}
