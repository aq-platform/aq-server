//! API error type shared by all routes: a status code plus an `ApiError` body.

use aq_protocol::{
    ApiError, BAD_REQUEST, CONFLICT, CREDENTIAL_REVOKED, CSRF_REJECTED, CompatibilityError,
    ENROLLMENT_INVALID, FORBIDDEN, IDENTITY_UNAVAILABLE, INTERNAL, INVALID_CREDENTIAL,
    INVALID_VERSION, MAINTENANCE, NOT_FOUND, UNAUTHENTICATED, UPDATE_IN_PROGRESS,
    UPDATES_UNAVAILABLE,
};
use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::identity::IdentityError;
use crate::store::StoreError;

/// Classification only; never contains an internal message or request data.
#[derive(Clone, Debug)]
pub(crate) struct RefusalContext {
    pub status: u16,
    pub code: String,
}

/// Response extension naming the typed cause of an [`AppError::Unavailable`]
/// refusal, so upload telemetry logs it instead of a generic `unavailable`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RefusalCause(pub &'static str);

/// The text the worker's result transport reads as final: it stops resending
/// the report and archives the attempt, freeing its slot.
const FINAL_FOR_WORKER: &str = "execution cancelled";

#[derive(Debug)]
pub enum AppError {
    Unauthenticated(String),
    Forbidden(String),
    TargetShareNotGranted(String),
    CsrfRejected(String),
    IdentityUnavailable(String),
    NotFound(String),
    BadRequest(String),
    InputDeadline,
    Conflict(String),
    ExternalSettlementRefused(&'static str, String),
    PullRequestInterventionRefused(&'static str, String),
    /// A delivery hold command refused with its typed code (409).
    DeliveryHoldRefused(&'static str, String),
    /// A stopped source-loss disposition or local-custody report refused with its typed code.
    SourceLossRefused(&'static str, String),
    SourceObservation(aq_role_settings::refusals::SourceFailure),
    WorkspaceSource(String),
    DefinitionIdentityConflict,
    WorkspaceServiceUnavailable,
    WorkspaceServicesUnsupported,
    RepositoryAdoptionUnavailable(&'static str),
    /// Fixed endpoint diagnostic; never includes database or terminal payloads.
    TerminalRelayFailure(&'static str),
    ExecutionCancelled,
    PayloadTooLarge(String),
    /// 426 with a `CompatibilityError` body.
    UnsupportedProtocol(CompatibilityError),
    InvalidCredential(String),
    CredentialRevoked,
    /// Unknown, expired or used code: deliberately indistinguishable.
    EnrollmentInvalid,
    UpdateInProgress(String),
    Maintenance(String),
    /// A dependency other than server maintenance refused (503, retryable):
    /// `cause` is the response code and the logged refusal reason.
    Unavailable {
        cause: &'static str,
        message: String,
    },
    /// A result the server will never record (409, final for the worker,
    /// which archives the attempt and frees its slot); `code` names why.
    ResultRefusedFinal {
        code: &'static str,
        detail: String,
    },
    ObservationQuota(String),
    UpdatesUnavailable(String),
    PhasePrepareUnavailable {
        stage: &'static str,
        cause: &'static str,
    },
    InvalidVersion(String),
    /// A row lock timed out or deadlocked (55P03, 40P01, 40001): 503 with `Retry-After`.
    Busy,
    Internal,
}

impl AppError {
    pub fn status(&self) -> StatusCode {
        match self {
            AppError::Unauthenticated(_) => StatusCode::UNAUTHORIZED,
            AppError::Forbidden(_)
            | AppError::TargetShareNotGranted(_)
            | AppError::CsrfRejected(_) => StatusCode::FORBIDDEN,
            AppError::IdentityUnavailable(_) | AppError::RepositoryAdoptionUnavailable(_) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            AppError::NotFound(_) => StatusCode::NOT_FOUND,
            AppError::BadRequest(_) => StatusCode::BAD_REQUEST,
            AppError::InputDeadline => StatusCode::UNPROCESSABLE_ENTITY,
            AppError::Conflict(_)
            | AppError::ExternalSettlementRefused(..)
            | AppError::PullRequestInterventionRefused(..)
            | AppError::DeliveryHoldRefused(..)
            | AppError::SourceLossRefused(..)
            | AppError::SourceObservation(_)
            | AppError::WorkspaceSource(_)
            | AppError::ExecutionCancelled
            | AppError::ResultRefusedFinal { .. }
            | AppError::WorkspaceServiceUnavailable
            | AppError::DefinitionIdentityConflict => StatusCode::CONFLICT,
            AppError::PayloadTooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            AppError::UnsupportedProtocol(_) => StatusCode::UPGRADE_REQUIRED,
            AppError::InvalidCredential(_) | AppError::CredentialRevoked => {
                StatusCode::UNAUTHORIZED
            }
            AppError::EnrollmentInvalid => StatusCode::BAD_REQUEST,
            AppError::UpdateInProgress(_) => StatusCode::CONFLICT,
            AppError::Maintenance(_)
            | AppError::Unavailable { .. }
            | AppError::WorkspaceServicesUnsupported
            | AppError::ObservationQuota(_)
            | AppError::UpdatesUnavailable(_)
            | AppError::PhasePrepareUnavailable { .. }
            | AppError::Busy => StatusCode::SERVICE_UNAVAILABLE,
            AppError::InvalidVersion(_) => StatusCode::BAD_REQUEST,
            AppError::Internal | AppError::TerminalRelayFailure(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }

    pub fn to_api_error(&self) -> ApiError {
        let (code, message) = match self {
            AppError::Unauthenticated(m) => (UNAUTHENTICATED, m.clone()),
            AppError::Forbidden(m) => (FORBIDDEN, m.clone()),
            AppError::TargetShareNotGranted(m) => ("target_share_not_granted", m.clone()),
            AppError::CsrfRejected(m) => (CSRF_REJECTED, m.clone()),
            AppError::IdentityUnavailable(m) => (IDENTITY_UNAVAILABLE, m.clone()),
            AppError::NotFound(m) => (NOT_FOUND, m.clone()),
            AppError::BadRequest(m) => (BAD_REQUEST, m.clone()),
            AppError::InputDeadline => (
                "input_deadline",
                aq_terminal_relay::Error::InputDeadline.to_string(),
            ),
            AppError::Conflict(m) => (CONFLICT, m.clone()),
            AppError::ExternalSettlementRefused(code, detail)
            | AppError::PullRequestInterventionRefused(code, detail)
            | AppError::DeliveryHoldRefused(code, detail)
            | AppError::SourceLossRefused(code, detail) => (*code, detail.clone()),
            AppError::SourceObservation(reason) => (reason.code(), reason.message().into()),
            AppError::WorkspaceSource(detail) => ("workspace_source_unavailable", detail.clone()),
            AppError::DefinitionIdentityConflict => (
                "admission_definition_identity_conflict",
                "Definition identity/version already retains different bytes; publish a new definition version".into(),
            ),
            AppError::WorkspaceServiceUnavailable => (
                CONFLICT,
                "Workspace service postgres is unavailable: no live worker lists an allowed environment that provides it. Continue without this service; no request was recorded.".into(),
            ),
            AppError::WorkspaceServicesUnsupported => (
                MAINTENANCE,
                "Task workspace services require an AQ server built with project_environments".into(),
            ),
            AppError::TerminalRelayFailure(code) => (
                *code,
                "Terminal relay failed; retry the request and inspect server diagnostics if it persists".into(),
            ),
            AppError::RepositoryAdoptionUnavailable(source) => (
                "repository_adoption_unavailable",
                format!("{source} is unavailable"),
            ),
            AppError::ExecutionCancelled => (CONFLICT, FINAL_FOR_WORKER.into()),
            AppError::ResultRefusedFinal { code, detail } => {
                (*code, format!("{FINAL_FOR_WORKER}: {detail}"))
            }
            AppError::PayloadTooLarge(m) => (BAD_REQUEST, m.clone()),
            AppError::UnsupportedProtocol(c) => (c.error.as_str(), c.message.clone()),
            AppError::InvalidCredential(m) => (INVALID_CREDENTIAL, m.clone()),
            AppError::CredentialRevoked => (
                CREDENTIAL_REVOKED,
                "this worker credential has been revoked; enroll the worker again".to_string(),
            ),
            AppError::EnrollmentInvalid => (
                ENROLLMENT_INVALID,
                "enrollment code is invalid, expired or already used".to_string(),
            ),
            AppError::UpdateInProgress(m) => (UPDATE_IN_PROGRESS, m.clone()),
            AppError::Maintenance(m) => (MAINTENANCE, m.clone()),
            AppError::Unavailable { cause, message } => (*cause, message.clone()),
            AppError::ObservationQuota(m) => (
                "observation_quota_exhausted",
                format!("{m}; retry the same batch after observation capacity is released or the observation limit is raised"),
            ),
            AppError::UpdatesUnavailable(m) => (UPDATES_UNAVAILABLE, m.clone()),
            AppError::PhasePrepareUnavailable { stage, cause } => (
                UPDATES_UNAVAILABLE,
                format!("phase Prepare {stage}: {cause}"),
            ),
            AppError::InvalidVersion(m) => (INVALID_VERSION, m.clone()),
            AppError::Busy => ("overloaded", "row lock contended; retry the same operation".into()),
            AppError::Internal => (INTERNAL, "internal server error".to_string()),
        };
        ApiError {
            error: code.to_string(),
            message,
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if matches!(self, AppError::InputDeadline) {
            return crate::dashboard_api::errors::ApiError::from(self).into_response();
        }
        if let AppError::UnsupportedProtocol(c) = &self {
            return (self.status(), Json(c.clone())).into_response();
        }
        let body = self.to_api_error();
        let context = RefusalContext {
            status: self.status().as_u16(),
            code: body.error.clone(),
        };
        aq_request_site::warn_refused(context.status, &context.code, &body.message);
        let mut response = (self.status(), Json(body)).into_response();
        if matches!(self, AppError::Busy) {
            (response.headers_mut()).insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        }
        if matches!(self, AppError::ObservationQuota(_)) {
            (response.headers_mut()).insert(header::RETRY_AFTER, HeaderValue::from_static("30"));
        }
        response.extensions_mut().insert(context);
        if let AppError::Unavailable { cause, .. } = &self {
            response.extensions_mut().insert(RefusalCause(cause));
        }
        response
    }
}

impl From<IdentityError> for AppError {
    fn from(e: IdentityError) -> Self {
        match e {
            IdentityError::Missing => {
                AppError::Unauthenticated("authentication required".to_string())
            }
            IdentityError::Invalid(reason) => {
                AppError::Unauthenticated(format!("invalid credential: {reason}"))
            }
            IdentityError::KeysUnavailable(reason) => {
                tracing::error!(%reason, "identity signing keys unavailable");
                AppError::IdentityUnavailable(
                    "identity provider signing keys are temporarily unavailable".to_string(),
                )
            }
        }
    }
}

/// A database failure: `Busy` when it is contention a caller may retry (a row
/// lock timeout, deadlock, statement timeout or an exhausted connection pool),
/// else `Internal`.
pub fn db(e: sqlx::Error) -> AppError {
    if aq_machine_control::is_contention(&e) || is_saturation(&e) {
        return AppError::Busy;
    }
    tracing::warn!(error = %e, "database error");
    AppError::Internal
}
/// A statement timeout (SQLSTATE 57014) or no pooled connection within the
/// acquire timeout: the database is saturated, not the request wrong.
pub fn is_saturation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::PoolTimedOut)
        || e.as_database_error()
            .and_then(|d| d.code())
            .is_some_and(|c| c == "57014")
}
impl From<aq_login_store::Error> for AppError {
    fn from(error: aq_login_store::Error) -> Self {
        match error {
            aq_login_store::Error::Db(e) => db(e),
            aq_login_store::Error::Store => AppError::Internal,
        }
    }
}
impl From<aq_machine_control::Error> for AppError {
    fn from(error: aq_machine_control::Error) -> Self {
        if let aq_machine_control::Error::Db(e) = error {
            return db(e);
        }
        tracing::warn!(%error, "machine control store error");
        AppError::Internal
    }
}
impl From<StoreError> for AppError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::EmailTaken => {
                AppError::Conflict("a user with that email already exists".to_string())
            }
            StoreError::Database(e) => db(e),
            e => {
                tracing::error!(error = %e, "store error");
                AppError::Internal
            }
        }
    }
}
