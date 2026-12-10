//! A project held by pending source exports (2026-12-07: 15 pending
//! reservations for two commits held a project for the hour before the
//! orphan reaper would act). The supervisor reads which quota holds the
//! project and the exact operations charged to it, then recovers one exact
//! operation at a time. Recovery replays the original Git export under its own
//! operation ID and records it through normal verified finalization. It never
//! releases a reservation, allocates another operation, waits on a live owner,
//! or touches another project; quotas and the orphan age are unchanged.
use super::{Reservation, orphans};
use crate::{
    AppState,
    authz::RequireOwner,
    error::{AppError, db},
    source_retention::profiled_base::{self, GitReceipt},
};
use aq_history_caps::{Hold, Kind, Scope, source_exports::pressure};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use serde_json::{Value, json};
use uuid::Uuid;

/// Operations listed by one read, and of those, how many Git is asked about.
const LISTED: i64 = 64;
const GIT_READS: usize = 16;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/projects/{project}/source-exports", get(show))
        .route(
            "/api/projects/{project}/source-exports/{operation}/reconcile",
            post(reconcile),
        )
}

fn hold(h: &Hold) -> Value {
    let (scope, id) = match h.scope {
        Scope::Node(n) => ("node", Some(n)),
        Scope::Project(p) => ("project", Some(p)),
        Scope::Global => ("global", None),
    };
    json!({"kind":h.kind,"scope":scope,"scope_id":id,"unit":if h.bytes {"bytes"} else {"rows"},
        "used":h.used,"limit":h.limit,"message":h.message()})
}

async fn holds(state: &AppState, project: Uuid, now: i64) -> Result<Vec<Value>, AppError> {
    let mut conn = state.store.pool.acquire().await.map_err(db)?;
    let holds = aq_history_caps::project_holds(&mut conn, project, now.max(0) as u64).await;
    Ok(holds.map_err(db)?.iter().map(hold).collect())
}

/// What to do about one pending operation, from what is known of it.
fn action(item: &pressure::Pending, git: Option<&GitReceipt>) -> &'static str {
    match git {
        _ if item.live_owner => "wait_for_live_owner",
        _ if item.linked => "preserve_linked",
        Some(GitReceipt::BindingChanged) => "preserve_binding_changed",
        Some(GitReceipt::Unavailable) | None => "observe_git",
        Some(receipt) if receipt.replayable() => "reconcile",
        Some(_) => "preserve_uncertain",
    }
}

async fn show(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path(project): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    crate::project_bindings::current(&state, project).await?;
    let now = (state.clock)().timestamp_millis();
    let at = now.max(0) as u64;
    let mut conn = state.store.pool.acquire().await.map_err(db)?;
    let usage = aq_history_caps::usage(&mut conn, Kind::SourceExports, Some(project), at);
    let usage = usage.await.map_err(db)?;
    let staging = match state.source_retention {
        Some(_) => {
            let limits = crate::source_retention::limits(&mut conn).await?;
            let used = aq_history_caps::staging_used(&mut conn, now).await;
            let used = used.map_err(db)?;
            let (limit, bundle) = (limits.max_staging_bytes, limits.max_bundle_bytes);
            let held = (used.max(0) as u64).saturating_add(bundle) > limit;
            json!({"used_bytes":used,"limit_bytes":limit,"bundle_bytes":bundle,"held":held})
        }
        None => Value::Null,
    };
    let (items, totals) = pressure::pending(&mut conn, project, LISTED)
        .await
        .map_err(db)?;
    let settled = pressure::recent_releases(&mut conn, project, LISTED)
        .await
        .map_err(db)?;
    let age = aq_role_settings::selection_defaults(&mut conn)
        .await
        .map_err(|_| AppError::Internal)?
        .source_export_orphan_age_ms as i64;
    drop(conn);
    let mut operations = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let scope = item.repository_id.as_deref().and_then(|r| r.parse().ok());
        let scope = scope.zip(item.binding_generation.map(|g| g.max(0) as u64));
        let git = match scope {
            Some((repository, generation)) if index < GIT_READS && !item.live_owner => Some(
                profiled_base::export_receipt(&state, item.operation_id, repository, generation)
                    .await,
            ),
            _ => None,
        };
        let created = item.created_at_ms;
        operations.push(json!({
            "operation_id": item.operation_id,
            "created_at_ms": created,
            "age_ms": created.map(|c| now.saturating_sub(c)),
            "orphan_release_at_ms": created.map(|c| c.saturating_add(age)),
            "reserved_bytes": item.reserved_bytes,
            "metadata_bytes": item.metadata_bytes,
            "project_revision": item.project_revision,
            "repository_id": item.repository_id,
            "binding_generation": item.binding_generation,
            "base": item.base,
            "linked": item.linked,
            "live_owner": item.live_owner,
            "git": git.as_ref().map_or(json!({"status":"not_read"}), GitReceipt::json),
            "action": action(item, git.as_ref()),
        }));
    }
    Ok(Json(json!({
        "project_id": project,
        "observed_at_ms": now,
        "holds": holds(&state, project, now).await?,
        "source_exports": {
            "rows": usage.scope_rows, "metadata_bytes": usage.scope_bytes,
            "row_limit": 256, "metadata_byte_limit": 67_108_864,
            "pending_rows": totals.rows, "pending_reserved_bytes": totals.reserved_bytes,
            "pending_metadata_bytes": totals.metadata_bytes,
        },
        "staging": staging,
        "orphan_age_ms": age,
        "operations": operations,
        "settled_operations": settled,
        "truncated": totals.rows > items.len() as i64,
    })))
}

async fn reconcile(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path((project, operation)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, AppError> {
    crate::project_bindings::current(&state, project).await?;
    let mut outcome = reconcile_one(&state, project, operation).await?;
    let now = (state.clock)().timestamp_millis();
    outcome["project_id"] = json!(project);
    outcome["operation_id"] = json!(operation);
    outcome["holds_after"] = json!(holds(&state, project, now).await?);
    Ok(Json(outcome))
}

fn reason(error: &AppError) -> &str {
    match error {
        AppError::Conflict(m) | AppError::UpdatesUnavailable(m) | AppError::Maintenance(m) => m,
        _ => "source export verification failed",
    }
}

/// One exact operation, under its owner lock for the whole replay and
/// finalization, as the producer holds it. Everything short of a verified
/// finalization leaves the reservation exactly as it was.
async fn reconcile_one(
    state: &AppState,
    project: Uuid,
    operation: Uuid,
) -> Result<Value, AppError> {
    let Some(mut owner) = orphans::try_own_operation(state, operation).await? else {
        return Ok(json!({"outcome":"preserved_live_owner"}));
    };
    let stored = pressure::owned_state(&mut owner, operation)
        .await
        .map_err(db)?
        .filter(|(owner_project, ..)| *owner_project == project);
    let Some((_, stored, linked)) = stored else {
        return Err(AppError::NotFound(
            "source export not found in this project".into(),
        ));
    };
    if linked {
        return Ok(json!({"outcome":"preserved_linked","state":stored}));
    }
    if stored != "pending" {
        return Ok(json!({"outcome":"unchanged","state":stored}));
    }
    let Some(Reservation::Pending(token)) =
        super::recover_existing(state, operation, project).await?
    else {
        return Ok(json!({"outcome":"unchanged","state":"verified"}));
    };
    let request = token.request();
    let receipt = profiled_base::export_receipt(
        state,
        operation,
        request.repository_id,
        request.binding_generation,
    )
    .await;
    if !receipt.replayable() {
        return Ok(json!({"outcome":"preserved","state":"pending","git":receipt.json()}));
    }
    let fact = match profiled_base::verify_export(state, &token).await {
        Ok(fact) => fact,
        Err(error) => {
            tracing::warn!(%operation, ?error, "source export replay left the reservation pending");
            return Ok(
                json!({"outcome":"preserved_export_pending","state":"pending",
                "git":receipt.json(),"error":reason(&error)}),
            );
        }
    };
    super::finalize(state, &token, &fact).await?;
    owner.rollback().await.map_err(db)?;
    tracing::info!(%project, %operation, "pending source export reconciled to verified");
    Ok(
        json!({"outcome":"verified","state":"verified","git":receipt.json(),
        "bundle_bytes":fact.bundle_bytes(),"bundle_digest":fact.bundle_digest()}),
    )
}
