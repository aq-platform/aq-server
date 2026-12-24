//! `provider.credential.reload`: re-read one configured subscription login
//! from its source file without a server restart (see
//! [`aq_login_store::rotation`]). The response is status only: the stored
//! version number and whether it changed, never a login, path or provider
//! text. The owner and the global supervisor reach it through the command
//! surface; the operation ID makes a retry replay the first response.
use crate::{AppState, authz::RequireOwner, error::AppError, error::db};
use aq_login_store::rotation::{self, ReloadError};
use axum::http::StatusCode;
use axum::{Json, Router, extract::State, routing::post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    operation_id: Uuid,
    /// `id@version` of the configured credential profile.
    credential: String,
    /// The configured credential's registry revision.
    revision: u64,
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/provider-credentials/reload", post(reload))
        .route("/api/provider-credentials/rejected", post(rejected))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rejected {
    credential: String,
    revision: u64,
    /// The provider's answer (`refresh_token_reused`, `invalid_grant`, or
    /// the text Codex prints for them). Classified here and never stored.
    provider_message: String,
    /// The stored version the refusal was seen on; omitted: the newest.
    version: Option<i64>,
}

/// `provider.credential.report_rejection`: the provider refused the stored
/// login, so the credential is marked `needs_reload` (visible in
/// `provider.accounts` and the digest, and not selected) until it is
/// reloaded, or for a login imported without a source file
/// (`provider.login.import`), until a newer one is imported. Nothing is
/// retried. Answers with the typed state only.
async fn rejected(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Json(report): Json<Rejected>,
) -> Result<Json<Value>, AppError> {
    let bad = || AppError::BadRequest("invalid provider rejection report".into());
    if report.provider_message.len() > 4096 || report.revision == 0 {
        return Err(bad());
    }
    let Some(rejection) = rotation::classify(&report.provider_message) else {
        return Err(AppError::BadRequest(
            "not a refresh_token_reused or invalid_grant answer".into(),
        ));
    };
    let registry = state
        .intelligence()
        .ok_or_else(|| AppError::NotFound("[intelligence] is not configured".into()))?;
    let profile = registry
        .credentials
        .iter()
        .find(|c| {
            c.revision == report.revision
                && aq_login_store::identity(&c.profile) == report.credential
        })
        .map(|c| c.profile.clone())
        .ok_or_else(|| {
            AppError::NotFound(format!(
                "{}: no such credential",
                ReloadError::UnknownCredential.code()
            ))
        })?;
    let now = (state.clock)().timestamp_millis().max(1);
    let marked = rotation::mark_needs_reload(
        &state.store.pool,
        &registry,
        &profile,
        report.revision,
        (rejection, report.version),
        now,
    )
    .await?;
    Ok(Json(json!({
        "credential": report.credential,
        "revision": report.revision,
        "state": marked.then_some("needs_reload"),
        "reason": marked.then_some(rejection.code()),
    })))
}

fn refused(error: ReloadError) -> AppError {
    let text = format!("{}: {error}", error.code());
    match error {
        ReloadError::UnknownCredential => AppError::NotFound(text),
        ReloadError::Internal => AppError::Internal,
        _ => AppError::Conflict(text),
    }
}

async fn receipt(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    (actor, operation): (Uuid, Uuid),
    digest: &str,
) -> Result<Option<(StatusCode, Json<Value>)>, AppError> {
    let row = sqlx::query(
        "SELECT payload_digest,response,http_status FROM credential_reload_operations WHERE actor_id=$1 AND operation_id=$2",
    )
    .bind(actor)
    .bind(operation)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let Some(row) = row else { return Ok(None) };
    if row.get::<String, _>("payload_digest") != digest {
        return Err(AppError::Conflict(
            "operation ID reused with changed content".into(),
        ));
    }
    let status = StatusCode::from_u16(row.get::<i32, _>("http_status") as u16)
        .map_err(|_| AppError::Internal)?;
    Ok(Some((status, Json(row.get("response")))))
}

async fn reload(
    State(state): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Json(request): Json<Request>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    if request.operation_id.is_nil()
        || request.revision == 0
        || request.credential.len() > 1100
        || !request.credential.contains('@')
    {
        return Err(AppError::BadRequest("invalid credential reload".into()));
    }
    let digest = aq_profiles::digest(&json!({"kind":"credential_reload","request":request}))
        .map_err(|_| AppError::BadRequest("invalid credential reload".into()))?;
    let key = (actor.id, request.operation_id);
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    // Serialize operation replays before taking the lineage lock; both the
    // receipt and the swap are durable in this transaction or neither is.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("credential-reload:{}:{}", key.0, key.1))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    if let Some(replay) = receipt(&mut tx, key, &digest).await? {
        return Ok(replay);
    }
    let registry = state
        .intelligence()
        .ok_or_else(|| AppError::NotFound("[intelligence] is not configured".into()))?;
    let now = (state.clock)().timestamp_millis().max(1);
    let credential = (request.credential.as_str(), request.revision);
    let (status, response) = match rotation::reload_in(&mut tx, &registry, credential, now).await {
        Ok(report) => (
            StatusCode::OK,
            json!({
            "operation_id": request.operation_id,
            "credential": request.credential,
            "revision": request.revision,
            "status": report.status,
            "version": report.version,
            }),
        ),
        Err(ReloadError::Internal) => return Err(AppError::Internal),
        Err(error) => {
            let error = refused(error);
            (error.status(), json!(error.to_api_error()))
        }
    };
    sqlx::query(
        "INSERT INTO credential_reload_operations(actor_id,operation_id,payload_digest,response,created_at_ms,http_status) VALUES($1,$2,$3,$4,$5,$6)",
    )
    .bind(key.0)
    .bind(key.1)
    .bind(&digest)
    .bind(&response)
    .bind(now)
    .bind(i32::from(status.as_u16()))
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok((status, Json(response)))
}

/// Stores the newest login of each configured source the owner's CLI
/// refreshed, so subsequent leases can use the current shared login, then
/// probes each stored login whose sign-in evidence is due
/// (`aq_login_store::sign_in::validate_due`), imported ones included. Reads
/// the live registry at every pass, so provider records added since start
/// are covered. Runs until `stop`; a failed pass is retried at the next one.
pub(crate) async fn run(state: AppState, mut stop: tokio::sync::watch::Receiver<bool>) {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(60);
    loop {
        tokio::select! {
            _ = stop.wait_for(|stopped| *stopped) => return,
            () = tokio::time::sleep(EVERY) => {}
        }
        let Some(registry) = state.intelligence() else {
            continue;
        };
        let now = (state.clock)().timestamp_millis().max(1);
        let reloaded = rotation::sync_sources(&state.store.pool, &registry, now).await;
        if reloaded > 0 {
            tracing::info!(reloaded, "stored a newer login from its configured source");
        }
        let probed = aq_login_store::sign_in::validate_due(&state.store.pool, &registry, now).await;
        if probed > 0 {
            tracing::debug!(probed, "recorded provider sign-in evidence");
        }
    }
}
