//! Same-origin human terminal operations and node-authenticated registration.
//! Payload rejection deliberately never returns serde's potentially sensitive input.
use super::{persistence::Result, service, service::MutationExt};
use crate::{AppState, authz::CurrentUser, error::AppError};
use aq_terminal_relay::{
    api::{MutationReply, TerminalInfo},
    draft::Register,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Path, Query, Request, State},
    http::HeaderMap,
    response::IntoResponse,
    routing::{MethodRouter, get, post},
};
use serde::de::DeserializeOwned;
use std::{future::Future, time::Duration};
use uuid::Uuid;
struct SafeJson<T>(T);
impl<T: DeserializeOwned + serde::Serialize> FromRequest<AppState> for SafeJson<T> {
    type Rejection = AppError;
    async fn from_request(req: Request, state: &AppState) -> Result<Self> {
        let identity = req
            .extensions()
            .get::<crate::admission::telemetry::Identity>()
            .cloned();
        let Json(value) = Json::<T>::from_request(req, state)
            .await
            .map_err(|_| AppError::BadRequest("invalid or oversized terminal JSON".into()))?;
        if let Some(identity) = identity
            && let Ok(metadata) = serde_json::to_value(&value)
        {
            identity.capture(&metadata);
        }
        Ok(Self(value))
    }
}

pub fn human_routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/api/v1/terminals/{terminal}/access", post(access))
        .route("/api/v1/terminals/{terminal}/mutations", post(mutate))
        .with_state(state.terminal_view())
        .merge(
            Router::new()
                .route("/api/v1/terminals/{terminal}", get(inspect))
                .route("/api/v1/terminals/{terminal}/output", get(output))
                .route("/api/v1/terminals/{terminal}/tail", get(tail))
                .route(
                    "/api/v1/terminals/{terminal}/receipts/{operation}",
                    get(receipt),
                )
                .with_state(state.terminal_read_view()),
        )
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(axum::middleware::map_response(
            move |mut response: axum::response::Response| {
                let clock = state.clock.clone();
                async move {
                    response.headers_mut().insert(
                        axum::http::header::CACHE_CONTROL,
                        "no-store".parse().unwrap(),
                    );
                    response
                        .headers_mut()
                        .entry("aq-terminal-server-time-ms")
                        .or_insert_with(|| {
                            ((clock)().timestamp_millis().max(0) as u64)
                                .to_string()
                                .parse()
                                .unwrap()
                        });
                    response
                }
            },
        ))
}
pub fn worker_routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/v1/terminal-relay/register", post(register))
        .route(
            "/v1/terminal-relay/poll",
            POLL.post(async |state, node, request| {
                super::peer::poll(&state, &node, &request).await
            }),
        )
        .route(
            "/v1/terminal-relay/output-poll",
            OUTPUT_POLL.post(async |state, node, request| {
                super::peer::output_poll(&state, &node, &request).await
            }),
        )
        .route(
            "/v1/terminal-relay/control-upload",
            CONTROL_UPLOAD
                .post(async |state, node, request| {
                    super::peer::control_upload(&state, &node, &request).await
                })
                .layer(DefaultBodyLimit::max(262144)),
        )
        .with_state(state.terminal_view())
        .merge(
            Router::new()
                .route(
                    "/v1/terminal-relay/upload",
                    UPLOAD.post(async |state, node, request| {
                        super::peer::upload(&state, &node, &request).await
                    }),
                )
                .with_state(state.terminal_upload_view()),
        )
        .layer(DefaultBodyLimit::max(1024 * 1024))
}
async fn inspect(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(terminal): Path<Uuid>,
) -> Result<Json<TerminalInfo>> {
    Ok(Json(service::inspect(&state, user.id, terminal).await?))
}
fn require_terminal(path: Uuid, bound: Uuid) -> Result<()> {
    if path != bound {
        return Err(AppError::BadRequest(
            "terminal path binding mismatch".into(),
        ));
    }
    Ok(())
}
async fn mutate(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(terminal): Path<Uuid>,
    SafeJson(request): SafeJson<service::Mutation>,
) -> Result<Json<MutationReply>> {
    require_terminal(terminal, request.binding().0.terminal_id)?;
    Ok(Json(service::mutate(&state, user.id, &request).await?))
}
async fn register(
    State(state): State<AppState>,
    headers: HeaderMap,
    SafeJson(request): SafeJson<Register>,
) -> Result<Json<MutationReply>> {
    let node = super::peer::authenticate(&state, &headers).await?;
    let info = service::register(&state, &node, &request).await?;
    Ok(Json(MutationReply::Registered {
        operation_id: request.operation_id,
        info,
    }))
}

#[derive(Clone, Copy)]
struct Endpoint {
    timeout_secs: u64,
    deadline_error: &'static str,
    failure_code: &'static str,
}
impl Endpoint {
    fn post<Q, R, F>(
        self,
        dispatch: impl Fn(AppState, super::peer::AuthenticatedNode, Q) -> F
        + Clone
        + Send
        + Sync
        + 'static,
    ) -> MethodRouter<AppState>
    where
        Q: DeserializeOwned + serde::Serialize + Send + 'static,
        R: serde::Serialize + Send + 'static,
        F: Future<Output = Result<R>> + Send + 'static,
    {
        post(
            move |State(state): State<AppState>,
                  headers: HeaderMap,
                  SafeJson(request): SafeJson<Q>| {
                let dispatch = dispatch.clone();
                async move {
                    // Authentication also acquires SQL connections. Give it and
                    // dispatch one budget rather than starting the clock after it.
                    let handled = async {
                        let node = super::peer::authenticate(&state, &headers)
                            .await
                            .map_err(|e| refusal(relay_failure(e, self.failure_code)))?;
                        dispatch(state, node, request)
                            .await
                            .map_err(|e| refusal(relay_failure(e, self.failure_code)))
                    };
                    let result =
                        tokio::time::timeout(Duration::from_secs(self.timeout_secs), handled)
                            .await
                            .unwrap_or_else(|_| {
                                Err((
                                    AppError::IdentityUnavailable(self.deadline_error.into()),
                                    "handler_deadline",
                                ))
                            });
                    match result {
                        Ok(reply) => Json(reply).into_response(),
                        // The typed reason names a server-side refusal in the admission
                        // counter and the telemetry ingress log; client errors keep
                        // their own refusal code.
                        Err((error, reason)) => {
                            let mut response = error.into_response();
                            if response.status().is_server_error() {
                                response
                                    .extensions_mut()
                                    .insert(crate::admission::telemetry::AdmissionReason(reason));
                            }
                            response
                        }
                    }
                }
            },
        )
    }
}

const POLL: Endpoint = Endpoint {
    timeout_secs: 22,
    deadline_error: "terminal poll deadline exceeded",
    failure_code: "terminal_poll_failed",
};

const OUTPUT_POLL: Endpoint = Endpoint {
    timeout_secs: 2,
    deadline_error: "terminal output poll deadline exceeded",
    failure_code: "terminal_output_poll_failed",
};

const UPLOAD: Endpoint = Endpoint {
    timeout_secs: 4,
    deadline_error: "terminal upload deadline exceeded",
    failure_code: "terminal_upload_failed",
};

const CONTROL_UPLOAD: Endpoint = Endpoint {
    timeout_secs: 4,
    deadline_error: "terminal control upload deadline exceeded",
    failure_code: "terminal_control_upload_failed",
};

async fn output(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(terminal): Path<Uuid>,
    Query(query): Query<aq_terminal_relay::api::ViewQuery>,
) -> Result<Json<aq_terminal_relay::api::OutputReply>> {
    Ok(Json(
        service::output(&state, user.id, terminal, &query).await?,
    ))
}

async fn access(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(terminal): Path<Uuid>,
    SafeJson(request): SafeJson<aq_terminal_relay::api::AccessUpdate>,
) -> Result<Json<MutationReply>> {
    require_terminal(terminal, request.terminal.terminal_id)?;
    Ok(Json(service::set_access(&state, user.id, &request).await?))
}

async fn receipt(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path((terminal, operation)): Path<(Uuid, Uuid)>,
) -> Result<Json<aq_session_api::InputReceipt>> {
    Ok(Json(
        service::receipt(&state, user.id, terminal, operation).await?,
    ))
}

async fn tail(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(terminal): Path<Uuid>,
    Query(query): Query<aq_terminal_relay::api::ViewQuery>,
) -> Result<(HeaderMap, Json<super::tail::TailReply>)> {
    let reply = super::tail::read(&state, user.id, terminal, &query).await?;
    let mut headers = HeaderMap::new();
    headers.insert(
        "aq-terminal-server-time-ms",
        reply
            .server_time_ms
            .to_string()
            .parse()
            .map_err(|_| AppError::Internal)?,
    );
    Ok((headers, Json(reply)))
}

/// A relay endpoint failure with the typed reason a 5xx refusal is counted and logged under.
fn refusal(error: AppError) -> (AppError, &'static str) {
    let reason = match &error {
        AppError::Busy => "database_busy",
        AppError::IdentityUnavailable(m) if m == super::persistence::OWNER_CHANGED => {
            "runtime_owner_changed"
        }
        AppError::IdentityUnavailable(_) => "relay_unavailable",
        e if e.status() == axum::http::StatusCode::SERVICE_UNAVAILABLE => "unavailable",
        _ => "handler_error",
    };
    (error, reason)
}

/// Keep authorization and domain refusals intact. Internal failures still fail
/// closed, with a fixed endpoint code that is safe to retain in worker evidence.
fn relay_failure(error: AppError, code: &'static str) -> AppError {
    match error {
        AppError::Internal => AppError::TerminalRelayFailure(code),
        other => other,
    }
}
