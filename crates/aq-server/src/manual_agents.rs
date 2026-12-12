mod logins;
mod session_login;
use crate::{AppState, authz::RequireOwner, internal_work, worker_api::authenticate_context};
use aq_manual_sessions::{Auth, Authentication, Error, Service};
use axum::{
    Router,
    extract::FromRequestParts,
    http::{HeaderMap, Request},
    response::IntoResponse,
};
pub(super) use session_login::routes as session_login_routes;
use std::sync::Arc;
pub(super) fn service(state: &AppState) -> Service {
    let user_state = state.clone();
    let owner: Auth = Arc::new(move |headers: HeaderMap| {
        let state = user_state.clone();
        Box::pin(async move {
            let (mut parts, _) = Request::new(()).into_parts();
            parts.headers = headers;
            RequireOwner::from_request_parts(&mut parts, &state)
                .await
                .map(|user| user.0.id)
                .map_err(|error| Error::from_response(error.into_response()))
        })
    });
    let node_state = state.clone();
    let node: Auth = Arc::new(move |headers: HeaderMap| {
        let state = node_state.clone();
        Box::pin(async move {
            let auth = authenticate_context(&state, &headers)
                .await
                .map_err(|error| Error::from_response(error.into_response()))?;
            if auth.delegated().is_some() {
                return Err(Error::enrolled_worker_required());
            }
            Ok(auth.id())
        })
    });
    let config = &state.config;
    let sources = aq_manual_sessions::configured_sources(config.profiled_execution.as_ref());
    let service = Service::new(
        state.store.pool.clone(),
        Authentication { owner, node },
        sources,
        state.store.manual_runtime.clone(),
    )
    .compute_witness(crate::profiled_execution::compute::manual_witness)
    .login_materials(logins::delivery(state.clone()))
    .browser_origin(
        config.server.public_origin.clone(),
        matches!(config.auth, crate::config::AuthConfig::Dev { .. }),
    );
    #[cfg(feature = "research_loops")]
    let service = {
        let state = state.clone();
        service.load_project_sources(Arc::new(move || {
            let state = state.clone();
            Box::pin(async move {
                let projects = crate::profiled_execution::config::effective::projects(
                    &state,
                    &state.store.pool,
                )
                .await?;
                Ok(projects
                    .into_iter()
                    .filter(|project| project.enabled)
                    .map(|project| (project.project_id, serde_json::json!(project.source)))
                    .collect())
            })
        }))
    };
    service
}

pub(super) fn supervisor_controls(state: &AppState) -> axum::Router<AppState> {
    aq_supervisor_control::Service::new(state.store.pool.clone(), service(state).owner)
        .with_list_pool(state.store.report_pool.clone())
        .routes()
}

pub(super) fn supervisor_terminals(state: &AppState) -> (Router<AppState>, Router<AppState>) {
    let pool = state.store.pool.clone();
    let clock = state.clock.clone();
    let producer: Auth = Arc::new(move |headers| {
        let (pool, clock) = (pool.clone(), clock.clone());
        Box::pin(async move {
            let rejected = || {
                Error(
                    axum::http::StatusCode::UNAUTHORIZED,
                    "Session credential required",
                )
            };
            let token = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .ok_or_else(rejected)?;
            let principal = aq_supervisor_control::authority::authenticate(
                &pool,
                token,
                "owner",
                clock().timestamp_millis() as u64,
            )
            .await?;
            if principal.generation != 0 {
                return Err(rejected());
            }
            Ok(sqlx::query_scalar(
                "SELECT conversation_id FROM supervisor_controls WHERE actor_id=$1",
            )
            .bind(principal.actor_id)
            .fetch_one(&pool)
            .await?)
        })
    });
    let mut service = service(state);
    let owner = service.owner.clone();
    service.owner = Arc::new(move |headers| {
        let owner = owner.clone();
        Box::pin(async move {
            if aq_supervisor_control::owner::DELEGATED_OWNER
                .try_with(|_| ())
                .is_ok()
                || headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.starts_with("Bearer aqsv1_"))
            {
                return Err(Error(
                    axum::http::StatusCode::FORBIDDEN,
                    "Owner terminal viewer required",
                ));
            }
            owner(headers).await
        })
    });
    service.supervisor_routes(producer)
}

pub(super) fn supervisor_nests(state: &AppState, owner: Option<Router>) -> Router<AppState> {
    let settings = (!cfg!(feature = "supervisor_full_access")).then(|| {
        crate::routing::settings_routes()
            .merge(crate::role_settings::admin_routes())
            .merge(internal_work::admin_routes())
            .merge(crate::playbook_authoring::admin_routes())
    });
    let human = crate::results_feedback::with_feed(Router::new())
        .merge(crate::agent_access::human::routes(state))
        .merge(crate::execution::api::inspection());
    let (clock, pool) = (state.clock.clone(), state.store.pool.clone());
    aq_supervisor_control::machine_routes(human, settings, owner, pool, clock)
}
