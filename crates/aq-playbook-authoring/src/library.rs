//! Scoped playbook library (spec 0023). Documents are saved independently of
//! compilation; the existing authoring engine owns compilation and publication.
pub(crate) mod differences;
mod history;
pub(crate) mod supervision;
use supervision::Access;
mod reads;
pub use reads::GraphCache;
pub mod settings;

use crate::{Error, Result, Server, store};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequestParts, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Scope {
    Server,
    Project { project_id: Uuid },
}

pub fn routes<S, O, E>() -> Router<S>
where
    S: Clone + Server,
    O: FromRequestParts<S> + Into<Uuid> + Send + 'static,
    E: From<Error> + IntoResponse + 'static,
{
    routes_with_graph_cache::<S, O, E>(GraphCache::default())
}

/// Mount the library with a shared artifact graph cache. Reuse it when rebuilding
/// a router for the same database; a fresh cache also supports persisted reads.
pub fn routes_with_graph_cache<S, O, E>(cache: GraphCache) -> Router<S>
where
    S: Clone + Server,
    O: FromRequestParts<S> + Into<Uuid> + Send + 'static,
    E: From<Error> + IntoResponse + 'static,
{
    let collection = get(list::<S, O, E>).post(create::<S, O, E>);
    let library = Router::new()
        .route("/", collection.clone())
        .route("/{id}", get(read::<S, O, E>).delete(remove::<S, O, E>))
        .route(
            "/{id}/description",
            get(description::<S, O, E>).put(edit::<S, O, E>),
        )
        .route(
            "/{id}/compiles",
            get(history::list::<S, O, E>).post(compile::<S, O, E>),
        )
        .route(
            "/{id}/compiles/{cid}/description",
            get(history::description::<S, O, E>),
        )
        .route(
            "/{id}/compiles/{cid}/answer",
            post(history::answer::<S, O, E>),
        )
        .route(
            "/{id}/compiles/{cid}/restore",
            post(history::restore::<S, O, E>),
        )
        .route("/{id}/graph", get(history::graph::<S, O, E>));
    // The first scoped clients used the shorter prefix. Keep both paths on
    // identical handlers and guards, including their trailing-slash list URLs.
    Router::new()
        .nest("/api/playbooks/library", library.clone())
        .route("/api/playbooks/library/", collection.clone())
        .nest("/api/playbooks", library)
        .route("/api/playbooks/", collection)
        .layer(axum::Extension(cache))
        .layer(DefaultBodyLimit::max(6 * 1024 * 1024))
}

#[derive(Deserialize)]
struct Filter {
    project_id: Option<Uuid>,
}

async fn list<S: Server, O, E: From<Error>>(
    State(s): State<S>,
    _: O,
    access: Access,
    Query(filter): Query<Filter>,
) -> std::result::Result<Json<Value>, E> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM playbook_sources WHERE deleted_at_ms IS NULL
         AND ($1::uuid IS NULL OR project_id IS NULL OR project_id=$1)
         AND (NOT $2 OR project_id IS NOT DISTINCT FROM $3::uuid)
         ORDER BY COALESCE(name,id),id",
    )
    .bind(filter.project_id)
    .bind(access.0.is_some())
    .bind(access.project())
    .fetch_all(s.as_ref())
    .await
    .map_err(Error::from)?;
    let mut items = Vec::new();
    for id in ids {
        items.push(node(s.as_ref(), &id).await?);
    }
    Ok(Json(json!({"items": items})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    name: String,
    scope: Scope,
    purpose: String,
}

async fn create<S: Server, O: Into<Uuid>, E: From<Error>>(
    State(s): State<S>,
    owner: O,
    access: Access,
    Json(body): Json<Create>,
) -> std::result::Result<Response, E> {
    crate::http::source_name("name", &body.name)?;
    if body.purpose.trim().is_empty() || body.purpose.len() > 1024 {
        return Err(Error::Invalid("purpose must be 1 to 1024 bytes".into()).into());
    }
    let id = Uuid::new_v4().to_string();
    let project = match body.scope {
        Scope::Server => None,
        Scope::Project { project_id } => Some(project_id),
    };
    if access.0.is_some() && project != access.project() {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    let by = access.by(s.as_ref(), owner.into()).await?;
    let mut tx = s.as_ref().begin().await.map_err(Error::from)?;
    let written = sqlx::query(
        "INSERT INTO playbook_sources(id,name,project_id,kind,binding,scope,purpose,
          judgment_purpose,commands,events,capabilities,facts,markdown,revision,updated_at_ms)
         VALUES($1,$2,$3,'registered',$1,'project',$4,'playbook_call','[]','[]','[]','[]','',1,$5)",
    )
    .bind(&id)
    .bind(&body.name)
    .bind(project)
    .bind(body.purpose)
    .bind(s.now_ms())
    .execute(&mut *tx)
    .await;
    match written {
        Err(sqlx::Error::Database(e)) if e.constraint() == Some("playbook_sources_scope_name") => {
            return Err(Error::Conflict(
                "A playbook with this name already exists in this scope".into(),
            )
            .into());
        }
        other => {
            other.map_err(Error::from)?;
        }
    }
    supervision::edited(&mut tx, &id, &by, s.now_ms()).await?;
    tx.commit().await.map_err(Error::from)?;
    Ok(Json(node(s.as_ref(), &id).await?).into_response())
}

pub async fn node(pool: &PgPool, id: &str) -> Result<Value> {
    let row = sqlx::query(
        "SELECT s.id,COALESCE(s.name,s.id) AS name,s.project_id,s.purpose,
         s.parent_source_id,s.revision,COALESCE(s.description_markdown,s.markdown) AS markdown,
         (SELECT artifact_digest FROM playbook_authoring_runs WHERE source_id=s.id AND active) AS active_artifact,
         (SELECT source_digest FROM playbook_authoring_runs WHERE source_id=s.id AND active) AS compiled_digest,
         (SELECT status FROM playbook_authoring_runs WHERE source_id=s.id ORDER BY id DESC LIMIT 1) AS latest_status,
         (SELECT source_digest FROM playbook_authoring_runs WHERE source_id=s.id ORDER BY id DESC LIMIT 1) AS latest_digest,
         (SELECT source_revision FROM playbook_authoring_runs WHERE source_id=s.id ORDER BY id DESC LIMIT 1) AS latest_revision,
         (SELECT differences FROM playbook_authoring_runs WHERE source_id=s.id ORDER BY id DESC LIMIT 1) AS differences
         FROM playbook_sources s WHERE s.id=$1 AND s.deleted_at_ms IS NULL",
    ).bind(id).fetch_optional(pool).await?
        .ok_or_else(|| Error::NotFound(format!("There is no playbook {id}")))?;
    let parent: Option<String> = row.try_get("parent_source_id")?;
    let markdown: Option<String> = row.try_get("markdown")?;
    let compiled: Option<String> = row.try_get("compiled_digest")?;
    let latest: Option<String> = row.try_get("latest_status")?;
    let latest_digest: Option<String> = row.try_get("latest_digest")?;
    let digest = markdown.as_deref().map(crate::source_digest);
    let revision: i64 = row.try_get("revision")?;
    let latest_revision: Option<i64> = row.try_get("latest_revision")?;
    let current_compile = latest_revision == Some(revision);
    let status = match latest.as_deref() {
        Some("running") if current_compile && latest_digest == digest => "compiling",
        Some("running") => "edited",
        Some("question") if current_compile && latest_digest == digest => "needs_answer",
        Some("failed" | "refused" | "unable") if current_compile && latest_digest == digest => {
            "failed"
        }
        _ if parent.is_none() && compiled.is_some() && digest != compiled => "edited",
        _ if parent.is_none() && compiled.is_none() && revision > 1 && digest != latest_digest => {
            "edited"
        }
        _ if compiled.is_some() => "compiled",
        _ => "never_compiled",
    };
    let project: Option<Uuid> = row.try_get("project_id")?;
    let scope = project.map_or(Scope::Server, |project_id| Scope::Project { project_id });
    let differences: Value = row
        .try_get::<Option<Value>, _>("differences")?
        .unwrap_or(json!([]));
    Ok(
        json!({"id": id, "name": row.try_get::<String,_>("name")?, "scope": scope,
        "purpose": row.try_get::<String,_>("purpose")?, "parent_id": parent,
        "revision": row.try_get::<i64,_>("revision")?, "status": status,
        "differing_cases": if !current_compile { 0 } else { differences.as_array().map_or(0, |d| d.iter().filter_map(|v| v["case"].as_str()).collect::<std::collections::BTreeSet<_>>().len()) },
        "active_artifact": row.try_get::<Option<String>,_>("active_artifact")?}),
    )
}

async fn read<S: Server, O, E: From<Error>>(
    State(s): State<S>,
    _: O,
    access: Access,
    Path(id): Path<String>,
) -> std::result::Result<Json<Value>, E> {
    let mut value = node(s.as_ref(), &id).await?;
    let artifact = history::artifact(s.as_ref(), &id, None).await?;
    reads::contract(&mut value, artifact.as_ref());
    value["called_by"] = history::called_by(s.as_ref(), &id, access).await?;
    Ok(Json(value))
}

async fn description<S: Server, O, E: From<Error>>(
    State(s): State<S>,
    _: O,
    _: Access,
    Path(id): Path<String>,
) -> std::result::Result<Json<Value>, E> {
    parent(s.as_ref(), &id).await?;
    let (markdown, revision) = store::stored_markdown(s.as_ref(), &id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("There is no description for {id}")))?;
    Ok(Json(json!({"markdown": markdown, "revision": revision})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    markdown: String,
    expected_revision: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    expected_revision: u64,
}

async fn edit<S: Server, O: Into<Uuid>, E: From<Error>>(
    State(s): State<S>,
    owner: O,
    access: Access,
    Path(id): Path<String>,
    Json(body): Json<Edit>,
) -> std::result::Result<Json<Value>, E> {
    parent(s.as_ref(), &id).await?;
    let by = access.by(s.as_ref(), owner.into()).await?;
    let mut tx = s.as_ref().begin().await.map_err(Error::from)?;
    let revision = save_description(
        &mut tx,
        &id,
        &body.markdown,
        body.expected_revision,
        &by,
        s.now_ms(),
    )
    .await?;
    tx.commit().await.map_err(Error::from)?;
    Ok(Json(json!({"revision": revision})))
}

/// All owner and delegated edits use the same revision fence and audit record.
/// A successful save never starts a compile by itself.
pub(crate) async fn save_description(
    conn: &mut sqlx::PgConnection,
    id: &str,
    markdown: &str,
    expected: u64,
    by: &Value,
    now: i64,
) -> Result<i64> {
    let revision: Option<i64> = sqlx::query_scalar(
        "UPDATE playbook_sources SET description_markdown=$2,revision=revision+1,updated_at_ms=$4
         WHERE id=$1 AND revision=$3 AND deleted_at_ms IS NULL AND parent_source_id IS NULL RETURNING revision",
    ).bind(id).bind(markdown).bind(i64::try_from(expected).map_err(|_| Error::Invalid("expected_revision".into()))?)
        .bind(now).fetch_optional(&mut *conn).await?;
    let revision =
        revision.ok_or_else(|| Error::Conflict("The playbook revision changed".into()))?;
    sqlx::query("UPDATE playbook_authoring_runs SET status='superseded',finished_at_ms=$2 WHERE source_id=$1 AND status='running'")
        .bind(id).bind(now).execute(&mut *conn).await?;
    supervision::edited(conn, id, by, now).await?;
    Ok(revision)
}

pub(crate) async fn parent(pool: &PgPool, id: &str) -> Result<()> {
    node(pool, id).await?;
    store::require_parent(pool, id).await
}

async fn compile<S: Server, O: Into<Uuid>, E: From<Error>>(
    State(s): State<S>,
    owner: O,
    access: Access,
    Path(id): Path<String>,
    Json(body): Json<Revision>,
) -> std::result::Result<Json<Value>, E> {
    parent(s.as_ref(), &id).await?;
    let revision = node(s.as_ref(), &id).await?["revision"].as_u64();
    if revision != Some(body.expected_revision) {
        return Err(Error::Conflict("The playbook revision changed".into()).into());
    }
    let by = access.by(s.as_ref(), owner.into()).await?;
    let run = crate::runs::requested_by(&s, &id, Some(body.expected_revision), Some(&by)).await?;
    if let Some(run) = run {
        crate::submit_run(&s, run).await?;
    }
    let run = match run {
        Some(run) => run,
        None => sqlx::query_scalar(
            "SELECT id FROM playbook_authoring_runs WHERE source_id=$1 AND active",
        )
        .bind(&id)
        .fetch_one(s.as_ref())
        .await
        .map_err(Error::from)?,
    };
    Ok(Json(json!({"compile_id": run.to_string()})))
}

async fn remove<S: Server, O, E: From<Error>>(
    State(s): State<S>,
    _: O,
    _: Access,
    Path(id): Path<String>,
    Query(body): Query<Revision>,
) -> std::result::Result<Response, E> {
    parent(s.as_ref(), &id).await?;
    let (_gate, mut tx) = crate::calls::lock(s.as_ref()).await?;
    let current: i64 =
        sqlx::query_scalar("SELECT revision FROM playbook_sources WHERE id=$1 FOR UPDATE")
            .bind(&id)
            .fetch_one(&mut *tx)
            .await
            .map_err(Error::from)?;
    if u64::try_from(current).ok() != Some(body.expected_revision) {
        return Err(Error::Conflict("The playbook revision changed".into()).into());
    }
    let assigned = settings::assigned(&mut tx, &id).await?;
    if !assigned.is_empty() {
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({"code": "playbook_assigned", "assigned": assigned})),
        )
            .into_response());
    }
    crate::complete::remove_unassigned(&s, &mut tx, &id).await?;
    tx.commit().await.map_err(Error::from)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Legacy compiler headers describe the catalog available to a source. Library
/// records expose the entire catalog and every active playbook, without storing
/// a permitted-command list or a caller policy on the record.
pub(crate) async fn engine_record(
    pool: &PgPool,
    mut record: crate::SourceRecord,
) -> Result<crate::SourceRecord> {
    let catalog = crate::request::pinned_catalog(&record)?;
    apply_catalog(&mut record, &catalog)?;
    record.callees = sqlx::query_scalar("SELECT s.binding FROM playbook_sources s JOIN playbook_authoring_runs r ON r.source_id=s.id AND r.active WHERE s.deleted_at_ms IS NULL ORDER BY s.binding")
        .fetch_all(pool).await?;
    Ok(record)
}

/// Store reads use the build's catalog. At compile time the running
/// namespace can have a more specific pin (Host10 on an environments
/// build). Derive the entire compiler header from that same pin.
pub(crate) fn apply_catalog(
    record: &mut crate::SourceRecord,
    catalog: &crate::model::Registry,
) -> Result<()> {
    record.commands = catalog.commands.keys().cloned().collect();
    record.events = catalog.events.keys().cloned().collect();
    record.capabilities =
        crate::compiler::draft::retain_registry(catalog, &record.commands, &record.events)
            .map_err(|e| Error::Invalid(e.to_string()))?
            .1;
    Ok(())
}
