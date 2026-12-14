//! Storage for owner-installed project execution entries. The server owns
//! policy validation and locks the project binding while changing its entry.
pub mod deletion;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use sqlx::{PgConnection, PgExecutor, types::Json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub struct Entry<P> {
    pub revision: u64,
    pub policy: P,
}

fn decode<P: DeserializeOwned>(entry: Value) -> sqlx::Result<P> {
    serde_json::from_value(entry).map_err(|error| sqlx::Error::Decode(error.into()))
}

pub async fn entry<'e, P: DeserializeOwned>(
    db: impl PgExecutor<'e>,
    project: Uuid,
) -> sqlx::Result<Option<Entry<P>>> {
    let row: Option<(i64, Value)> = sqlx::query_as(
        "SELECT e.revision, e.entry FROM project_execution_entries e
             JOIN project_execution_bindings b USING(project_id)
             WHERE project_id=$1 AND to_jsonb(b)->>'deleted' IS NULL",
    )
    .bind(project)
    .fetch_optional(db)
    .await?;
    row.map(|(revision, policy)| {
        Ok(Entry {
            revision: revision as u64,
            policy: decode(policy)?,
        })
    })
    .transpose()
}

pub async fn with_overrides<'e, P: DeserializeOwned + Clone>(
    db: impl PgExecutor<'e>,
    vault: &[P],
    id: impl Fn(&P) -> Uuid,
) -> sqlx::Result<Vec<P>> {
    let rows: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT project_id, entry FROM project_execution_entries
         JOIN project_execution_bindings b USING(project_id) WHERE to_jsonb(b)->>'deleted' IS NULL",
    )
    .fetch_all(db)
    .await?;
    let mut overrides: BTreeMap<Uuid, P> = rows
        .into_iter()
        .map(|(project, entry)| Ok((project, decode(entry)?)))
        .collect::<sqlx::Result<_>>()?;
    let mut projects = vault
        .iter()
        .map(|project| {
            overrides
                .remove(&id(project))
                .unwrap_or_else(|| project.clone())
        })
        .collect::<Vec<_>>();
    projects.extend(overrides.into_values());
    Ok(projects)
}

/// Count distinct configured projects when installing the vault or adding an
/// entry. Updating an existing project does not add to the count.
pub async fn count_if_added(
    conn: &mut PgConnection,
    vault: impl IntoIterator<Item = Uuid>,
    adding: Option<Uuid>,
) -> sqlx::Result<Option<usize>> {
    let stored: Vec<Uuid> = sqlx::query_scalar(
        "SELECT project_id FROM project_execution_entries
         JOIN project_execution_bindings b USING(project_id) WHERE to_jsonb(b)->>'deleted' IS NULL",
    )
    .fetch_all(conn)
    .await?;
    let mut ids: BTreeSet<_> = stored.into_iter().chain(vault).collect();
    if let Some(id) = adding
        && !ids.insert(id)
    {
        return Ok(None);
    }
    Ok(Some(ids.len()))
}

pub async fn has_enabled(conn: &mut PgConnection) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM project_execution_entries JOIN project_execution_bindings b USING(project_id)
         WHERE entry->'enabled' = 'true' AND to_jsonb(b)->>'deleted' IS NULL)",
    )
    .fetch_one(conn)
    .await
}

pub async fn save(
    conn: &mut PgConnection,
    project: Uuid,
    policy: &impl Serialize,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO project_execution_entries (project_id, revision, entry) VALUES ($1, 1, $2)
         ON CONFLICT (project_id) DO UPDATE
         SET revision=project_execution_entries.revision+1, entry=EXCLUDED.entry
         WHERE project_execution_entries.entry IS DISTINCT FROM EXCLUDED.entry",
    )
    .bind(project)
    .bind(Json(policy))
    .execute(conn)
    .await?;
    Ok(())
}

/// The owner explicitly enrolled this new repository for delivery. Keep the
/// choice on the exact bound generation, separate from vault-set projects.
pub async fn enroll(conn: &mut PgConnection, project: Uuid, operation: Uuid) -> sqlx::Result<bool> {
    let changed = sqlx::query(
        "UPDATE repository_onboardings o SET state = o.state || '{\"project_delivery\":true}'::jsonb
         FROM project_execution_bindings b WHERE b.project_id=$1 AND o.project_id=b.project_id
         AND o.operation_id=$2 AND o.step='bound' AND b.binding->>'repository_id'=o.repository_id::text
         AND b.binding->>'repository_binding_generation'=o.state->>'binding_generation'",
    )
    .bind(project)
    .bind(operation)
    .execute(conn)
    .await?;
    Ok(changed.rows_affected() == 1)
}

/// A disabled or deleted project does not require further main syncs.
pub async fn enrolled<'e>(
    db: impl PgExecutor<'e>,
    project: Option<Uuid>,
) -> sqlx::Result<BTreeSet<Uuid>> {
    let projects: Vec<Uuid> = sqlx::query_scalar(
        "SELECT o.project_id FROM repository_onboardings o JOIN project_execution_bindings b USING(project_id)
         WHERE ($1::uuid IS NULL OR o.project_id=$1) AND o.step='bound'
         AND o.state->'project_delivery'='true'::jsonb AND b.binding->'enabled'='true'::jsonb
         AND b.binding->>'repository_id'=o.repository_id::text
         AND b.binding->>'repository_binding_generation'=o.state->>'binding_generation'
         AND to_jsonb(b)->>'deleted' IS NULL",
    )
    .bind(project)
    .fetch_all(db)
    .await?;
    Ok(projects.into_iter().collect())
}
