//! Authenticated listener routes for aq-settings.
use crate::{
    AppState, agent_access::grant_check, authz::RequireOwner,
    dashboard_api::errors::preserve_error_contract,
};
use aq_agent_grants::{
    AuditCaller, AuditDecision, AuditEntry, Decision, Grant, Refusal, RefusalCode, Scope,
};
use aq_settings::{Actor, Backends, Caller, Error, Pattern, Service, transport};
use aq_swarm_settings::providers::Provider;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{OriginalUri, State},
    http::{HeaderMap, Method},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::json;
use std::sync::LazyLock;
use uuid::Uuid;

pub(crate) fn admin_routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/settings/list", get(owner))
        .route("/api/v1/settings/value", get(owner).put(owner))
}

pub(crate) fn machine_routes() -> Router<AppState> {
    Router::new()
        .route("/v1/supervisor/settings/list", get(supervisor))
        .route(
            "/v1/supervisor/settings/value",
            get(supervisor).put(supervisor),
        )
}

async fn owner(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    method: Method,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    let command = transport::command(&method, &uri);
    if aq_supervisor_control::read::acting_supervisor().is_some() {
        return preserve_error_contract(crate::commands::refuse(
            Refusal::error(
                RefusalCode::NotAvailable,
                command,
                "Use the supervisor settings route.",
            ),
            Uuid::new_v4(),
        ));
    }
    run(
        &state,
        Actor {
            caller: Caller::Owner,
            id: user.id,
            on_behalf_of: None,
        },
        command,
        transport::Request::parse(command, &uri, &body),
    )
    .await
}

async fn supervisor(
    State(state): State<AppState>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let command = transport::command(&method, &uri);
    let actor = match supervisor_actor(&state, &headers, command == transport::SET).await {
        Ok(actor) => actor,
        Err((code, message)) => {
            return crate::commands::refuse(Refusal::error(code, command, message), Uuid::new_v4());
        }
    };
    run(
        &state,
        actor,
        command,
        transport::Request::parse(command, &uri, &body),
    )
    .await
}

async fn supervisor_actor(
    state: &AppState,
    headers: &HeaderMap,
    write: bool,
) -> Result<Actor, (RefusalCode, &'static str)> {
    let unauthorized = (
        RefusalCode::Unauthorized,
        "A settings-scoped supervisor credential is required.",
    );
    let internal = (
        RefusalCode::Internal,
        "The settings authentication store is unavailable.",
    );
    let pool = &state.store.pool;
    let bearer = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .ok_or(unauthorized)?;
    let mut tx = pool.begin().await.map_err(|_| internal)?;
    let principal = aq_supervisor_control::authority::authenticate_in_transaction(
        pool,
        &mut tx,
        bearer,
        "settings",
        crate::execution::api::now(state),
    )
    .await
    .map_err(|e| {
        if e.0.is_server_error() {
            internal
        } else {
            unauthorized
        }
    })?;
    let caller = principal
        .project_id
        .map_or(Caller::GlobalSupervisor, Caller::ProjectSupervisor);
    let on_behalf_of = if write {
        match aq_supervisor_control::read::owner(&mut tx, principal.actor_id).await {
            Ok(owner) => Some(owner.id),
            Err(error) if error.0 == axum::http::StatusCode::FORBIDDEN => None,
            Err(_) => return Err(internal),
        }
    } else {
        None
    };
    tx.commit().await.map_err(|_| internal)?;
    Ok(Actor {
        caller,
        id: principal.actor_id,
        on_behalf_of,
    })
}

/// Every store backend, in one catalog (design §8.1).
static CATALOG: LazyLock<Vec<Pattern>> = LazyLock::new(|| {
    aq_settings::join(&[
        aq_role_settings::settings_backend::catalog(),
        aq_swarm_settings::settings_backend::SWARM_PATTERNS,
        aq_swarm_settings::settings_backend::PROVIDER_PATTERNS,
        aq_manual_sessions::settings_backend::PATTERNS,
        crate::notifications::settings_backend::PATTERNS,
        aq_login_store::settings_backend::PATTERNS,
        crate::milestones::settings::PATTERNS,
        crate::results_feedback::feed_settings::PATTERNS,
        crate::stall::settings::PATTERNS,
        crate::source_retention::admission::PATTERNS,
    ])
});

fn backends<'a>(state: &'a AppState, available: &[Provider]) -> Backends<'a> {
    let pool = &state.store.pool;
    Backends::new(
        &CATALOG,
        vec![
            Box::new(crate::milestones::settings::Store(pool.clone())),
            Box::new(crate::results_feedback::feed_settings::Store(pool.clone())),
            Box::new(crate::stall::settings::Store(pool.clone())),
            Box::new(crate::source_retention::admission::Store {
                pool: pool.clone(),
                git: state.source_retention.clone(),
            }),
            Box::new(aq_role_settings::settings_backend::RoleStore::new(
                pool,
                crate::project_bindings::role_references,
            )),
            Box::new(aq_swarm_settings::settings_backend::Swarm::new(pool)),
            Box::new(aq_swarm_settings::settings_backend::Providers::new(
                pool,
                available.to_vec(),
            )),
            Box::new(aq_manual_sessions::settings_backend::Workers::new(pool)),
            Box::new(crate::notifications::settings_backend::Routes::new(
                state.store.notification_pool.clone(),
            )),
            Box::new(aq_login_store::settings_backend::Credentials::new(
                pool,
                state.intelligence(),
            )),
        ],
    )
}

async fn run(
    state: &AppState,
    actor: Actor,
    command: &str,
    request: Result<transport::Request, Error>,
) -> Response {
    let request_id = Uuid::new_v4();
    let operation_id = request
        .as_ref()
        .ok()
        .and_then(transport::Request::operation_id);
    let pool = &state.store.pool;
    // Fails closed: without it, the global supervisor's own control is not owner-write.
    let stall_seed = crate::stall::settings::Store(pool.clone())
        .seed(state.config.workers.harness_silence_secs)
        .await;
    let global = aq_supervisor_control::settings_backend::global_conversation(pool).await;
    let available = crate::swarm_settings::available(state).await;
    let service = Service::new(pool)
        .with(backends(state, available.as_deref().unwrap_or(&[])))
        .with(crate::project_bindings::settings::Bindings(state))
        .with(
            crate::dashboard_api::performance::outcomes::settings::command::DeliveryReporting(pool),
        )
        .with(aq_manual_sessions::ManualSlots(pool))
        .with(aq_supervisor_control::ProjectSupervisor(pool))
        .with(aq_internal_work::settings_backend::InternalWork::new(pool))
        .with(aq_playbook_authoring::settings_backend::Routing::new(pool))
        .with(aq_playbook_authoring::settings_backend::Sources::new(state))
        .with(aq_supervisor_control::settings_backend::Supervisors::new(
            pool,
        ))
        .with(aq_machine_control::settings_backend::OwnerSwitch::new(pool))
        .global_conversation(global.as_ref().ok().copied().flatten());
    #[cfg(feature = "scoped_playbooks")]
    let service = service.with(aq_playbook_authoring::scoped_settings::Settings(pool));
    #[cfg(feature = "provider_records")]
    let service = service.with(aq_provider_records::settings::Settings(pool));
    let response = match (request, global, available, stall_seed) {
        (Ok(request), Ok(_), Ok(_), Ok(())) => {
            request
                .run(&service, actor, (state.clock)().timestamp_millis())
                .await
        }
        (Err(error), _, _, _) => Err(error),
        (_, Err(error), _, _) => Err(error.into()),
        (_, _, Err(_), _) => Err(Error::Internal),
        (_, _, _, Err(error)) => Err(error),
    };
    let nearest = match &response {
        Err(Error::Unknown(key)) => Some(
            service
                .nearest(actor.caller, key)
                .await
                .unwrap_or_else(|_| json!({"prefix": "", "children": []})),
        ),
        _ => None,
    };
    let grant = if command == transport::SET {
        "settings.admin"
    } else {
        "dashboard.read"
    };
    let decision = match &response {
        Ok(_) => Decision::Allow(Grant::new(grant, Scope::ProjectSelf)),
        Err(error) => Decision::Deny(error.refusal(command, request_id)),
    };
    let mut entry = AuditEntry::caller(
        AuditCaller {
            kind: actor.kind(),
            id: actor.id,
            attempt: None,
        },
        AuditDecision {
            command,
            grant: Some(grant),
            target: None,
            decision: &decision,
        },
        operation_id,
        request_id,
    );
    entry.project_id = actor.project();
    grant_check::audit(state, &entry).await;
    match response {
        Ok(value) => {
            #[cfg(feature = "provider_records")]
            if command == transport::SET
                && value["unit"] == aq_provider_records::settings::RATES
                && let Ok(mut conn) = pool.acquire().await
                && let Err(error) = crate::provider_records::refresh(state, &mut conn).await
            {
                tracing::warn!(?error, "rate cards will refresh at the next registry fence");
            }
            if command == transport::SET
                && value["replayed"] == false
                && value["unit"]
                    .as_str()
                    .is_some_and(|unit| unit.starts_with("global."))
            {
                crate::routing::author(state).await;
                // The same playbook authoring an owner route save starts.
                if let Some(path) = value["unit"]
                    .as_str()
                    .and_then(aq_role_settings::settings_backend::owner_path)
                {
                    aq_playbook_authoring::author_saved(state, path).await;
                }
                if let Ok(receipt) = serde_json::from_value(value.clone()) {
                    aq_playbook_authoring::settings_backend::after_set(state, &receipt).await;
                }
            }
            ([("Cache-Control", "no-store")], Json(value)).into_response()
        }
        Err(error) => preserve_error_contract(transport::respond(
            error.refusal(command, request_id),
            error.details(nearest),
        )),
    }
}
