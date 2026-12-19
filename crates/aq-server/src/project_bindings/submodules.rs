//! Owner configuration and validation of direct child mounts (Git submodules
//! M7). A mapping binds a literal parent path and the reviewed `.gitmodules`
//! declaration identity to a registered child project, repository and binding
//! generation. It requires the child's existing standing read share with the
//! parent, so tasks never ask per run. A URL, task text or worker request
//! cannot create or widen a mapping.
use super::{Result, bad, conflict};
use crate::{
    AppState,
    authz::RequireOwner,
    error::{AppError, db},
    profiled_execution::git_grant::workspaces::{extensions, submodules},
};
use aq_project_policy::{
    ExternalStatus,
    workspace::{Access, Denial, Disposition},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MapRequest {
    path: String,
    declaration_sha256: String,
    child_project_id: Uuid,
    /// The child repository and generation the owner reviewed; a rebinding
    /// since then refuses instead of silently following it.
    repository_id: Uuid,
    binding_generation: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckRequest {
    commit: String,
}

/// Git submodules M9: the structured request a parent task carries when it
/// is blocked by a writable child task whose delivery updates the pin.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PinUpdateRequest {
    /// Repeats of the same request with this ID replay the stored one.
    operation_id: Uuid,
    parent_task_id: Uuid,
    child_task_id: Uuid,
    /// The literal parent path of the mapped child.
    path: String,
    /// The pin A the parent records now; only A -> C is authorized.
    old_oid: String,
    /// The committed `.gitmodules` blob and the reviewed declaration identity.
    modules_blob_oid: String,
    declaration_sha256: String,
    /// The child binding the owner reviewed.
    child_repository_id: Uuid,
    child_binding_generation: u64,
}

pub(crate) fn owner_routes() -> Router<AppState> {
    Router::new()
        .route("/api/projects/{parent}/submodules", get(list).post(map))
        .route("/api/projects/{parent}/submodules/{mapping}", delete(unmap))
        .route("/api/projects/{parent}/submodules/check", post(check))
        .route(
            "/api/projects/{parent}/submodules/pin-updates",
            get(list_pin_updates).post(request_pin_update),
        )
        .route(
            "/api/projects/{parent}/submodules/pin-updates/{task}",
            get(show_pin_update).delete(withdraw_pin_update),
        )
}

async fn owner(tx: &mut sqlx::PgConnection, actor: Uuid) -> Result<()> {
    let role: Option<String> = sqlx::query_scalar("SELECT role FROM users WHERE id=$1 FOR SHARE")
        .bind(actor)
        .fetch_optional(tx)
        .await
        .map_err(db)?;
    if role.as_deref() != Some("owner") {
        return Err(AppError::Forbidden(
            "submodule mappings require a current owner".into(),
        ));
    }
    Ok(())
}
async fn lock(tx: &mut sqlx::PgConnection, parent: Uuid) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("submodules:{parent}"))
        .execute(tx)
        .await
        .map_err(db)?;
    Ok(())
}

async fn list(
    State(s): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path(parent): Path<Uuid>,
) -> Result<Json<Value>> {
    super::current(&s, parent).await?;
    let mut conn = s.store.pool.acquire().await.map_err(db)?;
    let mappings = submodules::mappings(&mut conn, parent).await.map_err(db)?;
    Ok(Json(json!({"project_id": parent, "mappings": mappings})))
}

/// Whether the child's binding grants the parent standing read access.
fn standing(parent: Uuid, child: &aq_project_policy::ProjectRecord) -> Result<()> {
    match aq_project_policy::workspace::disposition(parent, child, Access::Read) {
        Ok(Disposition::Preauthorized) => Ok(()),
        Ok(Disposition::NeedsApproval) | Err(Denial::ShareNotGranted) => {
            Err(AppError::TargetShareNotGranted(format!(
                "A child mount requires workspace.share.read or workspace.share.write on project {} scoped to project:{parent}; per-run requests are not used.",
                child.binding.project_id
            )))
        }
        Err(Denial::Ineligible(reason)) => Err(AppError::Forbidden(reason.into())),
    }
}

async fn map(
    State(s): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Path(parent): Path<Uuid>,
    Json(req): Json<MapRequest>,
) -> Result<Json<Value>> {
    if !submodules::safe_path(&req.path) {
        return Err(bad(
            "path must be a literal relative path without `..`, `.git` or absolute components",
        ));
    }
    let digest = &req.declaration_sha256;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(bad("declaration_sha256 must be 64 lower-case hex digits"));
    }
    let home = super::current(&s, parent).await?;
    if !home.binding.enabled {
        return Err(conflict("parent project is disabled"));
    }
    if req.child_project_id == parent {
        return Err(bad("a child must be a different project"));
    }
    let child = super::current(&s, req.child_project_id)
        .await
        .map_err(|e| match e {
            AppError::NotFound(_) => AppError::NotFound(
                "child project is not registered; onboard its repository first".into(),
            ),
            other => other,
        })?;
    let b = &child.binding;
    if b.repository_id == home.binding.repository_id {
        return Err(bad(
            "a child must use a different repository than its parent",
        ));
    }
    if b.repository_id != req.repository_id
        || b.repository_binding_generation != req.binding_generation
    {
        return Err(conflict(
            "child project binding changed; review its current repository and generation",
        ));
    }
    if child.validation.repository != ExternalStatus::Verified
        || child.validation.repository_id != b.repository_id
        || child.validation.repository_generation != Some(b.repository_binding_generation)
    {
        return Err(conflict("child repository binding is not verified"));
    }
    standing(parent, &child)?;
    let now = (s.clock)().timestamp_millis().max(0);
    let mut tx = s.store.pool.begin().await.map_err(db)?;
    owner(&mut tx, actor.id).await?;
    lock(&mut tx, parent).await?;
    super::workspace::fence_binding(&mut tx, parent, home.revision).await?;
    super::workspace::fence_binding(&mut tx, child.binding.project_id, child.revision).await?;
    let existing = submodules::mappings(&mut tx, parent).await.map_err(db)?;
    let mut replaced = None;
    for m in &existing {
        if m.path == req.path {
            let same = m.declaration_sha256 == req.declaration_sha256
                && m.child_project_id == req.child_project_id
                && m.child_repository_id == req.repository_id
                && m.child_binding_generation == req.binding_generation as i64;
            if same {
                tx.commit().await.map_err(db)?;
                return Ok(Json(json!(m)));
            }
            replaced = Some(m.mapping_id);
            continue;
        }
        let nested = |a: &str, b: &str| a.strip_prefix(b).is_some_and(|r| r.starts_with('/'));
        if nested(&m.path, &req.path) || nested(&req.path, &m.path) {
            return Err(conflict(&format!(
                "`{}` overlaps mapped path `{}`; only direct, non-overlapping children are supported",
                req.path, m.path
            )));
        }
        if m.child_project_id == req.child_project_id || m.child_repository_id == req.repository_id
        {
            return Err(conflict(&format!(
                "the child is already mapped at `{}`; a child is mounted once",
                m.path
            )));
        }
    }
    if replaced.is_none() && existing.len() >= 16 {
        return Err(conflict("a parent may map up to 16 direct children"));
    }
    let mut tasks = Vec::new();
    if let Some(old) = replaced {
        tasks = submodules::revoke(&mut tx, old).await.map_err(db)?;
        sqlx::query("DELETE FROM project_submodule_mappings WHERE mapping_id=$1")
            .bind(old)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    let mapping = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_submodule_mappings(mapping_id,parent_project_id,path,declaration_sha256,
           child_project_id,child_repository_id,child_binding_generation,configured_by,configured_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",
    )
    .bind(mapping)
    .bind(parent)
    .bind(&req.path)
    .bind(&req.declaration_sha256)
    .bind(req.child_project_id)
    .bind(req.repository_id)
    .bind(req.binding_generation as i64)
    .bind(actor.id)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    let created = submodules::mappings(&mut tx, parent)
        .await
        .map_err(db)?
        .into_iter()
        .find(|m| m.mapping_id == mapping)
        .ok_or(AppError::Internal)?;
    tx.commit().await.map_err(db)?;
    recheck(&s, parent, tasks).await;
    Ok(Json(json!(created)))
}

async fn unmap(
    State(s): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Path((parent, mapping)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>> {
    let mut tx = s.store.pool.begin().await.map_err(db)?;
    owner(&mut tx, actor.id).await?;
    lock(&mut tx, parent).await?;
    let found: Option<Uuid> = sqlx::query_scalar(
        "SELECT mapping_id FROM project_submodule_mappings WHERE mapping_id=$1 AND parent_project_id=$2 FOR UPDATE",
    )
    .bind(mapping)
    .bind(parent)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if found.is_none() {
        return Err(AppError::NotFound("submodule mapping not found".into()));
    }
    // Revocation removes every standing task source first: warm reuse and
    // resume of those tasks lose the child immediately.
    let tasks = submodules::revoke(&mut tx, mapping).await.map_err(db)?;
    sqlx::query("DELETE FROM project_submodule_mappings WHERE mapping_id=$1")
        .bind(mapping)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    recheck(&s, parent, tasks.clone()).await;
    Ok(Json(
        json!({"mapping_id": mapping, "revoked_tasks": tasks.len()}),
    ))
}

/// A configuration change re-evaluates waiting work once: tasks refused for a
/// child source of this parent, and tasks whose standing child was revoked,
/// are assessed again on the next poll instead of after their skip expires.
async fn recheck(s: &AppState, parent: Uuid, mut tasks: Vec<Uuid>) {
    if crate::role_settings::tables(s) {
        let refused: std::result::Result<Vec<Uuid>, _> = sqlx::query_scalar(
            "DELETE FROM task_offer_refusals WHERE project_id=$1 AND refusal->>'code'='submodule_source' RETURNING task_id",
        )
        .bind(parent)
        .fetch_all(&s.store.pool)
        .await;
        match refused {
            Ok(refused) => tasks.extend(refused),
            Err(error) => tracing::warn!(%parent, %error, "submodule refusals were not cleared"),
        }
    }
    tasks.sort();
    tasks.dedup();
    for task in tasks {
        aq_machine_control::skip_memo::forget(task);
    }
}

async fn check(
    State(s): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path(parent): Path<Uuid>,
    Json(req): Json<CheckRequest>,
) -> Result<Json<Value>> {
    if !aq_delivery::source_checks::hex40(&req.commit) {
        return Err(bad("commit must be a full 40-digit object ID"));
    }
    let home = super::current(&s, parent).await?;
    let repo = aq_delivery::source_checks::Repository {
        id: home.binding.repository_id,
        generation: home.binding.repository_binding_generation,
    };
    extensions::check(&s, parent, repo, &req.commit)
        .await
        .map(Json)
}

fn hex(value: &str, digits: usize) -> bool {
    value.len() == digits
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn pin_tables(s: &AppState) -> Result<()> {
    if submodules::pin_update::tables(s) {
        Ok(())
    } else {
        Err(AppError::Maintenance(
            "submodule pin updates need state format 318".into(),
        ))
    }
}

/// Record the structured pin update of a parent task. The child's mapping,
/// binding and standing share must be current; the old pin, metadata and
/// child binding are the reviewed values the transition must still match.
/// Nothing is authorized here: only the child's verified delivery does.
async fn request_pin_update(
    State(s): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Path(parent): Path<Uuid>,
    Json(req): Json<PinUpdateRequest>,
) -> Result<Json<Value>> {
    pin_tables(&s)?;
    if req.operation_id.is_nil() || req.parent_task_id.is_nil() || req.child_task_id.is_nil() {
        return Err(bad(
            "operation, parent task and child task IDs must not be nil",
        ));
    }
    if req.parent_task_id == req.child_task_id {
        return Err(bad(
            "the child task must be a different task than the parent",
        ));
    }
    if !submodules::safe_path(&req.path) {
        return Err(bad(
            "path must be a literal relative path without `..`, `.git` or absolute components",
        ));
    }
    if !hex(&req.old_oid, 40) || !hex(&req.modules_blob_oid, 40) {
        return Err(bad(
            "old_oid and modules_blob_oid must be full 40-digit object IDs",
        ));
    }
    if !hex(&req.declaration_sha256, 64) {
        return Err(bad("declaration_sha256 must be 64 lower-case hex digits"));
    }
    let home = super::current(&s, parent).await?;
    if !home.binding.enabled {
        return Err(conflict("parent project is disabled"));
    }
    let mut tx = s.store.pool.begin().await.map_err(db)?;
    owner(&mut tx, actor.id).await?;
    lock(&mut tx, parent).await?;
    let mapping = submodules::mappings(&mut tx, parent)
        .await
        .map_err(db)?
        .into_iter()
        .find(|m| m.path == req.path)
        .ok_or_else(|| {
            AppError::NotFound(format!(
                "`{}` is not a mapped child of this project; map it first",
                req.path
            ))
        })?;
    if mapping.declaration_sha256 != req.declaration_sha256
        || mapping.child_repository_id != req.child_repository_id
        || mapping.child_binding_generation as u64 != req.child_binding_generation
    {
        return Err(conflict(
            "the mapping's reviewed declaration or child binding differs from the request",
        ));
    }
    let child = super::current(&s, mapping.child_project_id).await?;
    let b = &child.binding;
    if !b.enabled
        || b.repository_id != req.child_repository_id
        || b.repository_binding_generation != req.child_binding_generation
    {
        return Err(conflict(
            "child project binding changed; review its current repository and generation",
        ));
    }
    standing(parent, &child)?;
    let existing = submodules::pin_update::load(&mut tx, req.parent_task_id)
        .await
        .map_err(db)?;
    if let Some(existing) = existing {
        let same = existing.operation_id == req.operation_id
            && existing.parent_project_id == parent
            && existing.child_task_id == req.child_task_id
            && existing.path == req.path
            && existing.old_oid == req.old_oid
            && existing.modules_blob_oid == req.modules_blob_oid
            && existing.declaration_sha256 == req.declaration_sha256
            && existing.child_repository_id == req.child_repository_id
            && existing.child_binding_generation as u64 == req.child_binding_generation;
        if same {
            return Ok(Json(json!(existing)));
        }
        return Err(conflict(
            "the parent task already carries a different pin update; withdraw it first",
        ));
    }
    let now = (s.clock)().timestamp_millis();
    let inserted = sqlx::query(
        "INSERT INTO submodule_pin_updates(parent_task_id,parent_project_id,parent_repository_id,
           parent_binding_generation,path,old_oid,modules_blob_oid,declaration_sha256,mapping_id,
           child_task_id,child_project_id,child_repository_id,child_binding_generation,
           operation_id,requested_by,requested_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)
         ON CONFLICT DO NOTHING",
    )
    .bind(req.parent_task_id)
    .bind(parent)
    .bind(home.binding.repository_id)
    .bind(home.binding.repository_binding_generation as i64)
    .bind(&req.path)
    .bind(&req.old_oid)
    .bind(&req.modules_blob_oid)
    .bind(&req.declaration_sha256)
    .bind(mapping.mapping_id)
    .bind(req.child_task_id)
    .bind(mapping.child_project_id)
    .bind(req.child_repository_id)
    .bind(req.child_binding_generation as i64)
    .bind(req.operation_id)
    .bind(actor.id)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    if inserted.rows_affected() != 1 {
        return Err(conflict(
            "the operation ID already names another pin update",
        ));
    }
    let created = submodules::pin_update::load(&mut tx, req.parent_task_id)
        .await
        .map_err(db)?
        .ok_or(AppError::Internal)?;
    tx.commit().await.map_err(db)?;
    recheck(&s, parent, vec![req.parent_task_id]).await;
    Ok(Json(json!(created)))
}

async fn list_pin_updates(
    State(s): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path(parent): Path<Uuid>,
) -> Result<Json<Value>> {
    pin_tables(&s)?;
    super::current(&s, parent).await?;
    let rows: Vec<submodules::pin_update::Request> = sqlx::query_as(
        "SELECT * FROM submodule_pin_updates WHERE parent_project_id=$1 ORDER BY requested_at_ms, parent_task_id",
    )
    .bind(parent)
    .fetch_all(&s.store.pool)
    .await
    .map_err(db)?;
    Ok(Json(json!({"project_id": parent, "pin_updates": rows})))
}

async fn show_pin_update(
    State(s): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path((parent, task)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>> {
    pin_tables(&s)?;
    let mut conn = s.store.pool.acquire().await.map_err(db)?;
    let row = submodules::pin_update::load(&mut conn, task)
        .await
        .map_err(db)?
        .filter(|r| r.parent_project_id == parent)
        .ok_or_else(|| AppError::NotFound("submodule pin update not found".into()))?;
    Ok(Json(json!(row)))
}

/// Withdraw a pin update. A sealed plan that still names it no longer
/// passes its fence, so a stale delivered mount is never served again.
async fn withdraw_pin_update(
    State(s): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Path((parent, task)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>> {
    pin_tables(&s)?;
    let mut tx = s.store.pool.begin().await.map_err(db)?;
    owner(&mut tx, actor.id).await?;
    lock(&mut tx, parent).await?;
    let removed: Option<Uuid> = sqlx::query_scalar(
        "DELETE FROM submodule_pin_updates WHERE parent_task_id=$1 AND parent_project_id=$2 RETURNING operation_id",
    )
    .bind(task)
    .bind(parent)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let Some(operation) = removed else {
        return Err(AppError::NotFound("submodule pin update not found".into()));
    };
    tx.commit().await.map_err(db)?;
    recheck(&s, parent, vec![task]).await;
    Ok(Json(
        json!({"parent_task_id": task, "operation_id": operation, "withdrawn": true}),
    ))
}
