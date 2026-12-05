//! A hand-started session's subscription login, leased from and written back to
//! the server's versioned login store (`profiled_execution::login_refresh`),
//! which stays the one source of truth: no login file is configured on the node.
//!
//! `POST /v1/worker/manual-agents/{id}/login` returns the newest stored login of
//! the session's provider (octet-stream, `aq-material-version`) to the node that
//! owns the session while the owner wants it running.
//! `POST /v1/worker/manual-agents/{id}/login/refresh?base_version=N` stores the
//! body as version N+1 while N is current (origin `refresh`) and otherwise
//! answers `409` with the current version, exactly like an attempt's write-back.
//!
//! For persistent supervisors, `POST /v1/supervisor/login` and
//! `POST /v1/supervisor/login/refresh?base_version=N` serve a Codex
//! supervisor's login the same way, authenticated by its session credential.
use crate::{
    AppState,
    error::{AppError, db},
    profiled_execution::{
        login_refresh::{
            self, HeadSource, Lineage, Origin, api::RefreshOutcome, append_locked, codex, head,
            head_digest, head_version, identity, lineage_locked, store::MAX_BYTES,
        },
        material::source_or_configured,
        material_api::VERSION_HEADER,
    },
    worker_api::{authenticate_context, lock_current_node},
};
use aq_intelligence_config::LoadedRegistry;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use sqlx::{Postgres, Transaction};
use std::sync::Arc;
use uuid::Uuid;
use zeroize::Zeroizing;

fn refused() -> AppError {
    AppError::Conflict("session login is not currently authorized".into())
}

pub(crate) fn routes(state: AppState) -> Router<AppState> {
    let router = Router::new()
        .route("/v1/worker/manual-agents/{id}/login", post(lease))
        .route("/v1/worker/manual-agents/{id}/login/refresh", post(refresh));

    let router = router
        .route("/v1/supervisor/login", post(supervisor::lease))
        .route("/v1/supervisor/login/refresh", post(supervisor::refresh));
    router
        .layer(DefaultBodyLimit::max(MAX_BYTES))
        .with_state(state)
}

/// The session's login lineage, locked for the rest of the transaction.
struct Held {
    tx: Transaction<'static, Postgres>,
    registry: Arc<LoadedRegistry>,
    index: usize,
    lineage: Lineage,
    provider: String,
}

/// The calling node owns session `id`, it is not stopped, and `live` accepts its
/// (status, desired_running); the login is the node's permitted subscription of
/// the provider the session's own spec names.
async fn held(
    state: &AppState,
    headers: &HeaderMap,
    id: Uuid,
    live: fn(&str, bool) -> bool,
) -> Result<Held, AppError> {
    let auth = authenticate_context(state, headers).await?;
    if auth.delegated().is_some() {
        return Err(AppError::Forbidden("An enrolled worker is required".into()));
    }
    let registry = state.config.intelligence.clone().ok_or_else(refused)?;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    sqlx::query("SET LOCAL lock_timeout='2s'")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    lock_current_node(&mut tx, &auth).await?;
    let session: Option<(Option<String>, String, bool)> = sqlx::query_as(
        "SELECT spec->>'provider',status,desired_running FROM manual_agent_sessions WHERE id=$1 AND node_id=$2 AND stopped_at_ms IS NULL FOR SHARE",
    )
    .bind(id)
    .bind(auth.id())
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let Some((Some(provider), status, desired)) = session else {
        return Err(refused());
    };
    if !live(&status, desired) {
        return Err(refused());
    }
    let node = auth.id();
    locked(state, tx, registry, provider, |r, p| {
        r.subscription_for(node, p)
    })
    .await
}

/// Fences the registry, picks the login with `select` and locks its lineage
/// in `tx`, which already holds the caller's authorization.
async fn locked(
    state: &AppState,
    mut tx: Transaction<'static, Postgres>,
    registry: Arc<LoadedRegistry>,
    provider: String,
    select: impl for<'r> Fn(
        &'r LoadedRegistry,
        &str,
    ) -> Option<(usize, &'r aq_selection::AuthorizedCredential)>,
) -> Result<Held, AppError> {
    crate::intelligence::fence_current_registry(state, &mut tx).await?;
    let (index, credential) = select(&registry, &provider).ok_or_else(|| {
        AppError::Conflict("No permitted server subscription is available for this provider".into())
    })?;
    let base = registry.fingerprints[index].clone().ok_or_else(refused)?;
    let lineage = lineage_locked(
        &mut tx,
        &identity(&credential.profile),
        credential.revision,
        &base,
    )
    .await?;
    Ok(Held {
        tx,
        registry,
        index,
        lineage,
        provider,
    })
}

async fn lease(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Response, AppError> {
    let held = held(&state, &headers, id, |status, desired| {
        desired && status != "pending"
    })
    .await?;
    lease_held(&state, held).await
}

/// The newest stored login of `held`'s lineage, with its version.
async fn lease_held(state: &AppState, mut held: Held) -> Result<Response, AppError> {
    if aq_login_store::rotation::unavailable(&mut held.tx, &held.lineage).await? {
        return Err(AppError::Conflict(
            "needs_reload: provider login was refused".into(),
        ));
    }
    let source = match (head(&held.lineage), &held.registry.config.material_store) {
        (Some(entry), Some(dir)) => Some(HeadSource::of(entry, dir)),
        (Some(_), None) => return Err(refused()),
        (None, _) => None,
    };
    let (registry, index) = (held.registry.clone(), held.index);
    let bytes = tokio::task::spawn_blocking(move || {
        source_or_configured(&registry, index, source.as_ref())
    })
    .await
    .map_err(|_| AppError::Internal)?
    .map_err(|_| AppError::Conflict("Server subscription login needs attention".into()))?;
    let now = (state.clock)().timestamp_millis();
    let refusal = login_refresh::lease_refusal(&mut held.tx, &held.provider, bytes.bytes(), now);
    if let Some(reason) = refusal.await? {
        return Err(AppError::Conflict(reason));
    }
    held.tx.commit().await.map_err(db)?;
    // As for an attempt's material: this one response copy leaves the server.
    let mut response = bytes.bytes().to_vec().into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        VERSION_HEADER,
        HeaderValue::from(head_version(&held.lineage)),
    );
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Based {
    base_version: i64,
}

async fn refresh(
    State(state): State<AppState>,
    headers: HeaderMap,
    (Path(id), Query(Based { base_version })): (Path<Uuid>, Query<Based>),
    body: Bytes,
) -> Result<Response, AppError> {
    let bytes = Arc::new(Zeroizing::new(body.to_vec()));
    drop(body);
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return Err(refused());
    }
    let held = held(&state, &headers, id, |status, _| {
        matches!(status, "running" | "stopping")
    })
    .await?;
    refresh_held(&state, held, base_version, bytes).await
}

/// Stores `bytes` as the next version of `held`'s lineage while
/// `base_version` is current (compare-and-swap); otherwise `409` with the
/// current version.
async fn refresh_held(
    state: &AppState,
    mut held: Held,
    base_version: i64,
    bytes: Arc<Zeroizing<Vec<u8>>>,
) -> Result<Response, AppError> {
    // Only a Codex login rotates; a Claude token is never written back.
    let dir = held.registry.config.material_store.clone();
    let Some(dir) = dir.filter(|_| held.provider == codex::PROVIDER) else {
        return Err(refused());
    };
    let current = head_version(&held.lineage);
    let outcome = |accepted, version, replayed| RefreshOutcome {
        accepted,
        version,
        replayed,
    };
    let outcome = if head_digest(&held.lineage) == aq_admission::Digest::of(&bytes).as_str() {
        // Already the newest version (a repeated write-back).
        outcome(true, current, true)
    } else if base_version != current {
        // Someone newer won: keep the current version.
        outcome(false, current, false)
    } else if !login_refresh::refresh_of_head(
        held.registry.clone(),
        held.index,
        held.lineage.head_source(&dir),
        bytes.clone(),
    )
    .await?
    {
        return Err(refused());
    } else {
        let now = (state.clock)().timestamp_millis();
        let previous = head_digest(&held.lineage).to_owned();
        let shared = bytes.clone();
        let (version, _) = append_locked(
            &mut held.tx,
            &dir,
            &held.lineage,
            aq_login_store::NewRevision {
                origin: Origin::Refresh,
                lease_id: None,
                bytes,
                now_ms: now,
            },
        )
        .await?;
        held.tx.commit().await.map_err(db)?;
        // The CLI that owns the login file keeps a refresh token the provider accepts.
        let publish = aq_login_store::rotation::publish_refresh(
            held.registry.clone(),
            held.index,
            previous,
            shared,
        );
        publish.await;
        outcome(true, version, false)
    };
    let status = if outcome.accepted {
        StatusCode::OK
    } else {
        StatusCode::CONFLICT
    };
    Ok((status, Json(outcome)).into_response())
}

/// A long-running Codex supervisor's login: the same lease and write-back,
/// authorized by the session credential of its current instance instead of a
/// node, and the provider's login open to every enrolled node.
mod supervisor {
    use super::*;

    async fn held(
        state: &AppState,
        headers: &HeaderMap,
        write_back: bool,
    ) -> Result<Held, AppError> {
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| {
                AppError::Unauthenticated("Supervisor session credential required".into())
            })?;
        let registry = state.config.intelligence.clone().ok_or_else(refused)?;
        let mut tx = state.store.pool.begin().await.map_err(db)?;
        sqlx::query("SET LOCAL lock_timeout='2s'")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let now =
            u64::try_from((state.clock)().timestamp_millis()).map_err(|_| AppError::Internal)?;
        let holder = aq_supervisor_control::login::authenticate(&mut tx, token, write_back, now)
            .await
            .map_err(|aq_manual_sessions::Error(status, message)| match status {
                StatusCode::UNAUTHORIZED => AppError::Unauthenticated(message.into()),
                _ => AppError::Busy,
            })?;
        // Only a Codex supervisor leases; a Claude one keeps its token file.
        if holder.harness != "codex" || holder.provider != codex::PROVIDER {
            return Err(refused());
        }
        locked(state, tx, registry, holder.provider, |r, p| {
            r.supervisor_subscription(p)
        })
        .await
    }

    pub(super) async fn lease(
        State(state): State<AppState>,
        headers: HeaderMap,
    ) -> Result<Response, AppError> {
        let held = held(&state, &headers, false).await?;
        lease_held(&state, held).await
    }

    pub(super) async fn refresh(
        State(state): State<AppState>,
        headers: HeaderMap,
        Query(Based { base_version }): Query<Based>,
        body: Bytes,
    ) -> Result<Response, AppError> {
        let bytes = Arc::new(Zeroizing::new(body.to_vec()));
        drop(body);
        if bytes.is_empty() || bytes.len() > MAX_BYTES {
            return Err(refused());
        }
        let held = held(&state, &headers, true).await?;
        refresh_held(&state, held, base_version, bytes).await
    }
}
