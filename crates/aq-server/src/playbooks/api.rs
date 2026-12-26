//! Optional preconfigured policy runtime. Existing admin auth/CSRF/maintenance
//! layers remain authoritative. D9 adds owner artifact install/validate,
//! binding activate/rollback and coding-default routes; no generic command or
//! synthetic host registration route is exposed.
use super::{domain::*, driver::Driver, service::PrepareRequest};
use crate::{AppState, authz::RequireOwner};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Semaphore;
use uuid::Uuid;
mod artifacts;
#[cfg(test)]
mod capacity_tests;

/// Places per lane. Run work (starts, admission retries, drives, recovery,
/// installs) keeps its two places: this gate is not what bounds how many
/// runs execute, the engine is. Reads have places of their own, so a page
/// that reads a deployment or a run never waits on, or uses up, run work
/// (task 30bce1b4).
const WORK_PLACES: usize = 2;
const CONTROL_PLACES: usize = 2;
const READ_PLACES: usize = 4;

struct Budget {
    work: Semaphore,
    control: Semaphore,
    read: Semaphore,
}
impl Budget {
    fn new() -> Self {
        Self {
            work: Semaphore::new(WORK_PLACES),
            control: Semaphore::new(CONTROL_PLACES),
            read: Semaphore::new(READ_PLACES),
        }
    }
}
/// The lane a refused request waited for, as the `reason` of its
/// `playbook_capacity_exhausted` answer: `run_capacity` refuses run work,
/// `read_capacity` a read, `control_capacity` a stop, revoke or cancel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lane {
    Run,
    Read,
    Control,
}
impl Lane {
    fn of(request: &Request) -> Self {
        let path = request.uri().path();
        let control = path.ends_with("/revoke")
            || path.ends_with("/cancel")
            || path.ends_with("/stop")
            || path.ends_with("/deactivate");
        let read = matches!(
            *request.method(),
            axum::http::Method::GET | axum::http::Method::HEAD
        );
        match (control, read) {
            (true, _) => Self::Control,
            (false, true) => Self::Read,
            (false, false) => Self::Run,
        }
    }
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Run => "run_capacity",
            Self::Read => "read_capacity",
            Self::Control => "control_capacity",
        }
    }
}
/// Seconds a refused caller waits before it retries (`Retry-After`).
const RETRY_AFTER_SECS: &str = "1";
/// 429 `playbook_capacity_exhausted`, refused before anything was done: the
/// lane that was full as `reason`, and when to retry as `Retry-After`.
pub(super) fn capacity_refused(lane: Lane) -> Response {
    let reason = lane.reason();
    let message = match lane {
        Lane::Run => {
            "Every place for starting or driving playbook runs is taken. Nothing was started; retry after the Retry-After delay."
        }
        Lane::Read => {
            "Every place for reading playbooks is taken. Nothing changed; retry after the Retry-After delay."
        }
        Lane::Control => {
            "Every place for stopping or cancelling playbook work is taken. Nothing changed; retry after the Retry-After delay."
        }
    };
    let body = json!({
        "code": Error::Overloaded.to_string(),
        "disposition": "refused",
        "retryable": true,
        "reason": reason,
        "message": message,
    });
    let mut response = (StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response();
    response.headers_mut().insert(
        axum::http::header::RETRY_AFTER,
        axum::http::HeaderValue::from_static(RETRY_AFTER_SECS),
    );
    response
}
async fn gate(State(budget): State<Arc<Budget>>, request: Request, next: Next) -> Response {
    let lane = Lane::of(&request);
    let places = match lane {
        Lane::Run => &budget.work,
        Lane::Read => &budget.read,
        Lane::Control => &budget.control,
    };
    let Ok(_permit) = places.try_acquire() else {
        return capacity_refused(lane);
    };
    next.run(request).await
}
/// The driver routes behind their per-lane places.
fn budgeted<S: Clone + Send + Sync + 'static>(routes: Router<S>) -> Router<S> {
    routes.layer(middleware::from_fn_with_state(
        Arc::new(Budget::new()),
        gate,
    ))
}
fn driver_routes() -> Router<AppState> {
    Router::new()
        .route("/api/playbooks/status", get(status))
        .route("/api/playbooks/decisions", get(decisions))
        .route("/api/playbooks/decisions/{handle}", get(decision))
        .route(
            "/api/playbooks/decisions/{handle}/answer",
            post(answer_decision),
        )
        .route("/api/playbooks/bindings/{id}", get(binding))
        .route("/api/playbooks/grants", post(grant))
        .route("/api/playbooks/grants/{id}/revoke", post(revoke))
        .route("/api/playbooks/admissions", post(prepare))
        .route("/api/playbooks/admissions/{id}", get(admission))
        .route(
            "/api/playbooks/admissions/{id}/recover",
            post(recover_admission),
        )
        .route(
            "/api/playbooks/admissions/{id}/retry",
            post(retry_admission),
        )
        .route(
            "/api/playbooks/events/{id}/retry",
            post(retry_event::<false>),
        )
        .route("/api/playbooks/events/{id}/hold", post(retry_event::<true>))
        .route("/api/playbooks/drive", post(drive))
        .route("/api/playbooks/recover", post(recover))
        .route("/api/playbooks/runs/{id}/cancel", post(cancel))
        .route("/api/playbooks/runs/{id}", get(inspect_run))
        .route("/api/playbooks/stop", post(stop))
        .layer(DefaultBodyLimit::max(65536))
        .merge(artifacts::routes())
}

// Without a runtime the library's /api/playbooks/{id} would also match
// driver commands such as POST /recover. Reserve the actual endpoints
// and return the normal missing-route response before extracting a driver.
pub(crate) fn unmounted_routes() -> Router<AppState> {
    #[cfg(feature = "scoped_playbooks")]
    {
        driver_routes().route_layer(middleware::from_fn(|_: Request, _: Next| async {
            crate::error::AppError::NotFound("no such route".into()).into_response()
        }))
    }
    #[cfg(not(feature = "scoped_playbooks"))]
    Router::new()
}

pub fn routes(driver: Arc<Driver>) -> Router<AppState> {
    budgeted(driver_routes().layer(Extension(driver.clone())))
        // Inspection reads have their own queued gate, not the work budget.
        .merge(super::inspection::routes(driver))
}
fn owner(driver: &Driver, id: Uuid) -> Result<&Driver> {
    if driver.service.namespace.owner_user_id != id {
        return Err(Error::Forbidden);
    }
    Ok(driver)
}

async fn decisions(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
) -> Result<Json<Value>> {
    Ok(Json(
        json!({"decisions": d.service.decisions(user.id, None).await?}),
    ))
}

async fn decision(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    State(state): State<AppState>,
    Path(handle): Path<Uuid>,
) -> Result<Json<Value>> {
    let decision = d
        .service
        .decisions(user.id, Some(handle))
        .await?
        .pop()
        .ok_or(Error::Forbidden)?;
    let (task, documents) = crate::agent_access::human::decision_subject(
        &state,
        user,
        &decision.namespace,
        decision.request.subject_id(),
    )
    .await
    .map(|(task, documents)| (Some(task), documents))
    .unwrap_or_default();
    let mut view = serde_json::to_value(decision)?;
    view["subject_task_id"] = json!(task);
    view["produced_knowledge_ids"] = json!(documents);
    Ok(Json(view))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionAnswer {
    choice: String,
    note: Option<String>,
}

async fn answer_decision(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    Path(handle): Path<Uuid>,
    Json(r): Json<DecisionAnswer>,
) -> Result<Response> {
    match d
        .service
        .answer_decision(user.id, handle, &r.choice, r.note.as_deref())
        .await
    {
        Ok(answer) if answer.outcome != "expired" => {
            Ok(Json(json!({"outcome": answer.outcome, "output": answer.output})).into_response())
        }
        Ok(_) | Err(Error::Conflict) => Err(Error::Conflict),
        Err(Error::Forbidden) => Ok((
            StatusCode::FORBIDDEN,
            Json(json!({"code":"playbook_scope_refused"})),
        )
            .into_response()),
        Err(err) => Err(err),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
/// The project a delegated project supervisor acts for, if the request is one.
pub(super) fn supervisor_project(
    supervisor: Option<Extension<aq_supervisor_control::read::DelegatedSupervisor>>,
) -> Option<Uuid> {
    supervisor.and_then(|Extension(s)| s.project_id)
}
async fn status(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    State(state): State<AppState>,
    supervisor: Option<Extension<aq_supervisor_control::read::DelegatedSupervisor>>,
) -> Result<Json<Value>> {
    owner(&d, user.id)?;
    let registry = d.service.registry();
    // Where each active authored playbook is on its way back into the engine
    // after this start (task 7817fa9e); `degraded` until delivery is back.
    let reinstall = state.internal_work.authoring().reinstalls().view();
    let mut status = json!({"namespace":d.service.namespace,"catalog_digest":digest(&registry)?,"registered_commands":registry.commands.keys().collect::<Vec<_>>(),"automatic_driver":d.automatic_state()!="manual","automatic_driver_state":d.automatic_state(),"automatic_driver_reason":d.drive_reason(),"capacity":d.capacity_status(),"retention":d.retention_status(),"synchronous_calls_interruptible":false,"playbook_reinstall":reinstall});
    match supervisor_project(supervisor) {
        // Held events carry no project: they stay with the owner and the
        // global supervisor (task 95309e37).
        Some(project) => status["scope"] = json!({"project_id":project}),
        None => status["held_events"] = json!(d.service.held_events().await?),
    }
    Ok(Json(status))
}
async fn binding(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    owner(&d, user.id)?;
    Ok(Json(d.inspect_binding(id).await?))
}
async fn grant(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    Json(r): Json<grants::GrantRequest>,
) -> Result<Json<Value>> {
    owner(&d, user.id)?;
    d.service
        .grant_for(
            user.id,
            r.grant_id,
            r.scope,
            r.expires_at_ms,
            r.resume_delivery_operation_id,
        )
        .await?;
    Ok(Json(
        json!({"grant_id":r.grant_id,"disposition":"retained"}),
    ))
}
async fn revoke(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    Path(id): Path<Uuid>,
    Json(_): Json<Empty>,
) -> Result<Json<Value>> {
    owner(&d, user.id)?.service.revoke(user.id, id).await?;
    Ok(Json(json!({"grant_id":id,"disposition":"revoked"})))
}
async fn prepare(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    Json(r): Json<PrepareRequest>,
) -> Result<impl IntoResponse> {
    owner(&d, user.id)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(d.service.prepare(user.id, r).await?),
    ))
}
async fn admission(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    owner(&d, user.id)?;
    Ok(Json(d.service.admission(user.id, id).await?.status))
}
async fn recover_admission(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    Path(id): Path<Uuid>,
    Json(_): Json<Empty>,
) -> Result<impl IntoResponse> {
    owner(&d, user.id)?;
    Ok(Json(d.admission(user.id, id, true).await?))
}
async fn retry_admission(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    Path(id): Path<Uuid>,
    Json(_): Json<Empty>,
) -> Result<impl IntoResponse> {
    owner(&d, user.id)?;
    let held = d.service.admission(user.id, id).await?.status.status == "unknown";
    let mut status = serde_json::to_value(d.admission(user.id, id, false).await?)?;
    if held {
        status["warning"] = "Its earlier outcome was unknown: the engine may already have run it, so this retry may run the work again.".into();
    }
    Ok(Json(status))
}
async fn retry_event<const HOLD: bool>(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    Path(id): Path<Uuid>,
    Json(_): Json<Empty>,
) -> Result<Json<Value>> {
    owner(&d, user.id)?;
    d.service.retry_event(user.id, id, HOLD).await?;
    Ok(Json(
        json!({"event_id":id,"disposition":if HOLD {"held"} else {"pending"}}),
    ))
}
async fn drive(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    Json(_): Json<Empty>,
) -> Result<impl IntoResponse> {
    owner(&d, user.id)?;
    Ok(Json(d.quantum().await?))
}
async fn recover(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    supervisor: Option<Extension<aq_supervisor_control::read::DelegatedSupervisor>>,
    Json(_): Json<Empty>,
) -> Result<impl IntoResponse> {
    owner(&d, user.id)?;
    Ok(Json(
        d.recover_report(supervisor_project(supervisor)).await?,
    ))
}
async fn cancel(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    Path(id): Path<String>,
    Json(_): Json<Empty>,
) -> Result<impl IntoResponse> {
    owner(&d, user.id)?.cancel_run(id).await?;
    Ok(Json(json!({"disposition":"requested"})))
}
async fn stop(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    Json(_): Json<Empty>,
) -> Result<impl IntoResponse> {
    owner(&d, user.id)?;
    d.stop().await?;
    Ok(Json(
        json!({"disposition":"driver_stopped","queued_messages":"retained"}),
    ))
}

/// Only finite typed stop/revoke/cancel routes survive maintenance or use the
/// execution control budget. No prefix grants general mutation authority.
pub(crate) fn cancellation_path(path: &str) -> bool {
    if path == "/api/playbooks/stop" {
        return true;
    }
    if let Some(id) = path
        .strip_prefix("/api/playbooks/grants/")
        .and_then(|s| s.strip_suffix("/revoke"))
    {
        return Uuid::parse_str(id).is_ok();
    }
    if let Some(id) = path
        .strip_prefix("/api/playbooks/runs/")
        .and_then(|s| s.strip_suffix("/cancel"))
    {
        return [("run-", 16), ("event-sha256:", 64)]
            .iter()
            .any(|(prefix, len)| {
                id.strip_prefix(prefix)
                    .is_some_and(|s| s.len() == *len && s.bytes().all(|b| b.is_ascii_hexdigit()))
            });
    }
    false
}

async fn inspect_run(
    RequireOwner(user): RequireOwner,
    Extension(d): Extension<Arc<Driver>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse> {
    owner(&d, user.id)?;
    Ok(Json(d.inspect_run(id).await?))
}

#[cfg(test)]
mod tests {
    use super::cancellation_path;

    #[test]
    fn cancellation_routes_require_exact_typed_identifiers() {
        assert!(cancellation_path("/api/playbooks/stop"));
        assert!(cancellation_path(&format!(
            "/api/playbooks/grants/{}/revoke",
            uuid::Uuid::nil()
        )));
        for (prefix, length) in [("run-", 16), ("event-sha256:", 64)] {
            let path = |id: String| format!("/api/playbooks/runs/{prefix}{id}/cancel");
            assert!(cancellation_path(&path("aB09".repeat(length / 4))));
            for id in [
                "a".repeat(length - 1),
                "a".repeat(length + 1),
                "g".repeat(length),
                "/".repeat(length),
                "é".repeat(length / 2),
            ] {
                assert!(!cancellation_path(&path(id)));
            }
        }
        for path in [
            "/api/playbooks/stop/",
            "/api/playbooks/grants/no/revoke",
            "/api/playbooks/runs/run-/cancel",
            "/api/playbooks/bindings/id/deactivate",
            "/other/stop",
            "/api/playbooks/runs/run-0000000000000000/cancel/extra",
        ] {
            assert!(!cancellation_path(path), "{path}");
        }
    }
}
