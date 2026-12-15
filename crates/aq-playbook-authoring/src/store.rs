//! The `playbook_sources` table: the built-in record is written by the
//! server at start, a registered one by its owner or a supervisor.
use crate::{Error, Result, SourceKind, SourceRecord, now_ms};
use aq_internal_work::Purpose;
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Postgres, Row, Transaction, postgres::PgRow, types::Json};
use std::collections::BTreeSet;
use uuid::Uuid;

const COLUMNS: &str = "id,kind,binding,scope,purpose,judgment_purpose,commands,events,capabilities,facts,revision,callees";
const BINDING_KEY: &str = "playbook_sources_binding_key";

fn decode(row: &PgRow) -> Result<SourceRecord> {
    let kind: String = row.try_get("kind")?;
    let purpose: String = row.try_get("judgment_purpose")?;
    let revision: i64 = row.try_get("revision")?;
    let names = |column: &str| -> Result<BTreeSet<String>> {
        Ok(row.try_get::<Json<BTreeSet<String>>, _>(column)?.0)
    };
    Ok(SourceRecord {
        id: row.try_get("id")?,
        kind: SourceKind::parse(&kind).ok_or(Error::Corrupt)?,
        binding: row.try_get("binding")?,
        scope: row.try_get("scope")?,
        purpose: row.try_get("purpose")?,
        judgment_purpose: serde_json::from_value(Value::String(purpose))
            .map_err(|_| Error::Corrupt)?,
        commands: names("commands")?,
        events: names("events")?,
        capabilities: names("capabilities")?,
        facts: row.try_get::<Json<Vec<String>>, _>("facts")?.0,
        callees: row.try_get::<Json<Vec<String>>, _>("callees")?.0,
        revision: u64::try_from(revision).map_err(|_| Error::Corrupt)?,
    })
}

fn purpose_text(purpose: Purpose) -> String {
    let value = serde_json::to_value(purpose).unwrap_or_default();
    value.as_str().unwrap_or_default().to_owned()
}

/// The source `id`, if there is one.
pub async fn get(pool: &PgPool, id: &str) -> Result<Option<SourceRecord>> {
    let row = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM playbook_sources WHERE id=$1 AND deleted_at_ms IS NULL"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let record = row.as_ref().map(decode).transpose()?;
    #[cfg(feature = "scoped_playbooks")]
    let record = match record {
        Some(record) => Some(crate::library::engine_record(pool, record).await?),
        None => None,
    };
    Ok(record)
}

pub(crate) async fn require_parent(db: impl sqlx::PgExecutor<'_>, id: &str) -> Result<()> {
    let parent: Option<String> =
        sqlx::query_scalar("SELECT parent_source_id FROM playbook_sources WHERE id=$1")
            .bind(id)
            .fetch_optional(db)
            .await?
            .flatten();
    if let Some(parent) = parent {
        return Err(Error::Conflict(format!(
            "Manage child playbook {id} through its source {parent}"
        )));
    }
    Ok(())
}

/// A registered source's stored Markdown and its record revision. `None` for
/// an unknown source and for the built-in one, whose Markdown the host keeps.
pub async fn stored_markdown(pool: &PgPool, id: &str) -> Result<Option<(String, u64)>> {
    let text = if cfg!(feature = "scoped_playbooks") {
        "COALESCE(description_markdown,markdown)"
    } else {
        "markdown"
    };
    let row: Option<(String, i64)> = sqlx::query_as(&format!(
        "SELECT {text},revision FROM playbook_sources WHERE id=$1 AND {text} IS NOT NULL
            AND deleted_at_ms IS NULL"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(|(text, revision)| Ok((text, u64::try_from(revision).map_err(|_| Error::Corrupt)?)))
        .transpose()
}

/// Writes the built-in `record` (the server calls it at start). Once it is
/// stored, the same record changes nothing; a different one (a newer server)
/// replaces it and takes the next revision.
pub async fn ensure_builtin(pool: &PgPool, record: &SourceRecord) -> Result<()> {
    if record.kind != SourceKind::Builtin {
        return Err(Error::Invalid(format!(
            "{} is not a built-in source",
            record.id
        )));
    }
    #[cfg(feature = "scoped_playbooks")]
    if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM playbook_sources WHERE id=$1)")
        .bind(&record.id)
        .fetch_one(pool)
        .await?
    {
        return initialize_description(pool, &record.id).await;
    }
    write(pool, record, None, None).await?;
    #[cfg(feature = "scoped_playbooks")]
    initialize_description(pool, &record.id).await?;
    Ok(())
}

#[cfg(feature = "scoped_playbooks")]
async fn initialize_description(pool: &PgPool, id: &str) -> Result<()> {
    sqlx::query("UPDATE playbook_sources s SET description_markdown=COALESCE(CASE s.id WHEN 'delivery' THEN r.delivery_markdown WHEN 'routing' THEN r.routing_markdown END,'') FROM role_settings r WHERE r.singleton AND s.id=$1 AND s.description_markdown IS NULL")
        .bind(id).execute(pool).await?;
    Ok(())
}

/// Registers `record` with its Markdown, or, for a source already registered
/// under that id, replaces both and takes the next revision when either
/// changed. A binding another source uses, or the id of a built-in source, is
/// a conflict.
pub async fn register(pool: &PgPool, record: &SourceRecord, markdown: &str) -> Result<()> {
    register_by(pool, record, markdown, None).await
}

pub(crate) async fn register_by(
    pool: &PgPool,
    record: &SourceRecord,
    markdown: &str,
    by: Option<&Value>,
) -> Result<()> {
    if record.kind != SourceKind::Registered {
        return Err(Error::Invalid(format!(
            "{} is not a registered source",
            record.id
        )));
    }
    write(pool, record, Some(markdown), by).await
}

async fn write(
    pool: &PgPool,
    record: &SourceRecord,
    markdown: Option<&str>,
    _by: Option<&Value>,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query(&format!(
        "SELECT {COLUMNS},markdown,deleted_at_ms,parent_source_id FROM playbook_sources WHERE id=$1 FOR UPDATE"
    ))
    .bind(&record.id)
    .fetch_optional(&mut *tx)
    .await?;
    let mut record = record.clone();
    if let Some(row) = &row {
        if row
            .try_get::<Option<String>, _>("parent_source_id")?
            .is_some()
        {
            return Err(Error::Conflict(format!(
                "{} belongs to a parent source",
                record.id
            )));
        }
        if record.kind == SourceKind::Builtin {
            record.callees = row.try_get::<Json<Vec<String>>, _>("callees")?.0;
        }
    }
    validate_callees(&mut tx, &record).await?;
    let Some(revision) = next_revision(row.as_ref(), &record, markdown)? else {
        return Ok(());
    };
    let used: Option<String> =
        sqlx::query_scalar("SELECT id FROM playbook_sources WHERE binding=$1 AND id<>$2")
            .bind(&record.binding)
            .bind(&record.id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(other) = used {
        return Err(binding_used(&record.binding, &other));
    }
    upsert(&mut tx, &record, markdown, revision, None).await?;
    #[cfg(feature = "scoped_playbooks")]
    if let Some(by) = _by {
        sqlx::query("UPDATE playbook_sources SET description_markdown=$2 WHERE id=$1")
            .bind(&record.id)
            .bind(markdown)
            .execute(&mut *tx)
            .await?;
        crate::library::supervision::edited(&mut tx, &record.id, by, now_ms()).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn validate_callees(tx: &mut Transaction<'_, Postgres>, record: &SourceRecord) -> Result<()> {
    if record.callees.is_empty() {
        return Ok(());
    }
    let known: Vec<String> = sqlx::query_scalar(
        "SELECT binding FROM playbook_sources
         WHERE binding=ANY($1) AND id<>$2 AND binding<>$3
           AND deleted_at_ms IS NULL AND parent_source_id IS NULL",
    )
    .bind(&record.callees)
    .bind(&record.id)
    .bind(&record.binding)
    .fetch_all(&mut **tx)
    .await?;
    let known: BTreeSet<_> = known.into_iter().collect();
    if let Some(binding) = record
        .callees
        .iter()
        .find(|binding| !known.contains(*binding))
    {
        return Err(Error::Invalid(format!(
            "Callee {binding} must be the binding of another registered or built-in source"
        )));
    }
    Ok(())
}

fn next_revision(
    row: Option<&PgRow>,
    record: &SourceRecord,
    markdown: Option<&str>,
) -> Result<Option<u64>> {
    let Some(row) = row else { return Ok(Some(1)) };
    let stored = decode(row)?;
    if stored.kind != record.kind {
        return Err(kind_taken(record));
    }
    let text: Option<String> = row.try_get("markdown")?;
    let deleted: Option<i64> = row.try_get("deleted_at_ms")?;
    // The old binding would stay live in the engine with nothing to
    // stop it: a source keeps its binding for as long as it exists.
    if stored.binding != record.binding && deleted.is_none() {
        return Err(Error::Conflict(format!(
            "{} is bound to {}; a source's binding cannot be changed",
            record.id, stored.binding
        )));
    }
    let unchanged = stored.same_as(record) && text.as_deref() == markdown;
    if unchanged && deleted.is_none() {
        return Ok(None);
    }
    Ok(Some(stored.revision + 1))
}

pub(crate) async fn upsert(
    tx: &mut Transaction<'_, Postgres>,
    record: &SourceRecord,
    markdown: Option<&str>,
    revision: u64,
    child: Option<(&str, &str)>,
) -> Result<()> {
    let written = sqlx::query(
        "INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,commands,
            events,capabilities,facts,markdown,revision,updated_at_ms,callees,parent_source_id,child_name)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)
         ON CONFLICT(id) DO UPDATE SET binding=EXCLUDED.binding,scope=EXCLUDED.scope,
            purpose=EXCLUDED.purpose,judgment_purpose=EXCLUDED.judgment_purpose,
            commands=EXCLUDED.commands,events=EXCLUDED.events,
            capabilities=EXCLUDED.capabilities,facts=EXCLUDED.facts,markdown=EXCLUDED.markdown,
            revision=EXCLUDED.revision,updated_at_ms=EXCLUDED.updated_at_ms,deleted_at_ms=NULL,
            callees=EXCLUDED.callees
         WHERE playbook_sources.kind=EXCLUDED.kind
           AND playbook_sources.parent_source_id IS NOT DISTINCT FROM EXCLUDED.parent_source_id",
    )
    .bind(&record.id)
    .bind(record.kind.as_str())
    .bind(&record.binding)
    .bind(&record.scope)
    .bind(&record.purpose)
    .bind(purpose_text(record.judgment_purpose))
    .bind(Json(&record.commands))
    .bind(Json(&record.events))
    .bind(Json(&record.capabilities))
    .bind(Json(&record.facts))
    .bind(markdown)
    .bind(i64::try_from(revision).map_err(|_| Error::Corrupt)?)
    .bind(now_ms())
    .bind(Json(&record.callees))
    .bind(child.map(|(parent, _)| parent))
    .bind(child.map(|(_, name)| name))
    .execute(&mut **tx)
    .await;
    match written {
        // Another source took the binding after the check above.
        Err(sqlx::Error::Database(e)) if e.constraint() == Some(BINDING_KEY) => {
            Err(binding_used(&record.binding, "another source"))
        }
        Err(e) => Err(e.into()),
        // A source of the other kind took the id after the read above.
        Ok(done) if done.rows_affected() == 0 => Err(kind_taken(record)),
        Ok(_) => Ok(()),
    }
}

pub(crate) async fn write_child(
    tx: &mut Transaction<'_, Postgres>,
    record: &SourceRecord,
    parent: &str,
    name: &str,
) -> Result<u64> {
    let old: Option<i64> = sqlx::query_scalar(
        "SELECT revision FROM playbook_sources WHERE id=$1 AND parent_source_id=$2",
    )
    .bind(&record.id)
    .bind(parent)
    .fetch_optional(&mut **tx)
    .await?;
    let revision = u64::try_from(old.unwrap_or_default()).map_err(|_| Error::Corrupt)? + 1;
    upsert(tx, record, None, revision, Some((parent, name))).await?;
    #[cfg(feature = "scoped_playbooks")]
    sqlx::query("UPDATE playbook_sources child SET project_id=p.project_id,name=COALESCE(p.name,p.id)||'.'||$3 FROM playbook_sources p WHERE child.id=$1 AND p.id=$2")
        .bind(&record.id).bind(parent).bind(name).execute(&mut **tx).await?;
    Ok(revision)
}

fn kind_taken(record: &SourceRecord) -> Error {
    let other = match record.kind {
        SourceKind::Builtin => "a registered",
        SourceKind::Registered => "a built-in",
    };
    Error::Conflict(format!("{} is already {other} source", record.id))
}

fn binding_used(binding: &str, by: &str) -> Error {
    Error::Conflict(format!("The binding {binding} is already used by {by}"))
}

/// Every source, by id.
pub async fn list(pool: &PgPool) -> Result<Vec<SourceRecord>> {
    let rows = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM playbook_sources
         WHERE deleted_at_ms IS NULL AND parent_source_id IS NULL ORDER BY id"
    ))
    .fetch_all(pool)
    .await?;
    rows.iter().map(decode).collect()
}

/// Receipts `playbook_source_operations` keeps.
const EDITS_KEPT: i64 = 4096;

/// The request digest and the revision an edit under `operation` saved.
pub async fn edit_receipt(
    conn: &mut PgConnection,
    operation: Uuid,
) -> Result<Option<(String, String, u64)>> {
    let row: Option<(String, String, i64)> = sqlx::query_as(
        "SELECT source_id,request_digest,revision FROM playbook_source_operations WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_optional(conn)
    .await?;
    row.map(|(source, digest, revision)| {
        Ok((
            source,
            digest,
            u64::try_from(revision).map_err(|_| Error::Corrupt)?,
        ))
    })
    .transpose()
}

/// Records the revision an edit under `operation` saved, keeping the newest receipts.
pub async fn record_edit(
    conn: &mut PgConnection,
    operation: Uuid,
    id: &str,
    digest: &str,
    revision: u64,
) -> Result<()> {
    let revision = i64::try_from(revision).map_err(|_| Error::Corrupt)?;
    sqlx::query(
        "INSERT INTO playbook_source_operations(operation_id,source_id,request_digest,revision,created_at_ms)
         VALUES($1,$2,$3,$4,$5)",
    )
    .bind(operation)
    .bind(id)
    .bind(digest)
    .bind(revision)
    .bind(now_ms())
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM playbook_source_operations WHERE operation_id IN (
            SELECT operation_id FROM playbook_source_operations
            ORDER BY created_at_ms DESC, operation_id OFFSET $1)",
    )
    .bind(EDITS_KEPT)
    .execute(conn)
    .await?;
    Ok(())
}

/// Replaces the Markdown of the registered source `id` when its revision is
/// still `expected`, and returns the new revision; `None` when the revision
/// moved (or the source is gone or built in).
pub async fn update_markdown(
    conn: &mut PgConnection,
    id: &str,
    markdown: &str,
    expected: u64,
) -> Result<Option<u64>> {
    let revision: Option<i64> = sqlx::query_scalar(
        "UPDATE playbook_sources SET markdown=$2,revision=revision+1,updated_at_ms=$4
         WHERE id=$1 AND kind='registered' AND deleted_at_ms IS NULL
           AND parent_source_id IS NULL AND revision=$3
         RETURNING revision",
    )
    .bind(id)
    .bind(markdown)
    .bind(i64::try_from(expected).map_err(|_| Error::Invalid("expected_revision".into()))?)
    .bind(now_ms())
    .fetch_optional(conn)
    .await?;
    revision
        .map(|revision| u64::try_from(revision).map_err(|_| Error::Corrupt))
        .transpose()
}

/// Replaces a registered source's Markdown and optional callees when its revision is still
/// `expected`, and returns the new revision. With an operation ID, a repeat
/// of the same edit returns the revision the first one saved, and the same
/// ID with another edit is a conflict.
pub async fn set_markdown(
    pool: &PgPool,
    id: &str,
    markdown: &str,
    expected: u64,
    operation: Option<Uuid>,
    callees: Option<&[String]>,
) -> Result<u64> {
    set_markdown_by(pool, id, markdown, expected, operation, callees, None).await
}

pub(crate) async fn set_markdown_by(
    pool: &PgPool,
    id: &str,
    markdown: &str,
    expected: u64,
    operation: Option<Uuid>,
    callees: Option<&[String]>,
    _by: Option<&Value>,
) -> Result<u64> {
    require_parent(pool, id).await?;
    let record = (get(pool, id).await?)
        .ok_or_else(|| Error::NotFound(format!("There is no playbook source {id}")))?;
    if record.kind != SourceKind::Registered {
        return Err(Error::Conflict(format!(
            "{id} is a built-in source: its document is edited where the server keeps it"
        )));
    }
    let mut request =
        serde_json::json!({"source_id": id, "markdown": markdown, "expected_revision": expected});
    if let Some(callees) = callees {
        request["callees"] = serde_json::json!(callees);
    }
    let digest = crate::source_digest(&request.to_string());
    let mut tx = pool.begin().await?;
    if let Some(operation) = operation {
        // Serializes a retry with the first request.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text,0))")
            .bind(operation)
            .execute(&mut *tx)
            .await?;
        if let Some((source, saved, revision)) = edit_receipt(&mut tx, operation).await? {
            if source != id || saved != digest {
                return Err(Error::Conflict(
                    "This operation ID was already used for another edit".into(),
                ));
            }
            return Ok(revision);
        }
    }
    if let Some(callees) = callees {
        let updated = SourceRecord {
            callees: callees.to_vec(),
            ..record
        };
        validate_callees(&mut tx, &updated).await?;
    }
    let revision = update_markdown(&mut tx, id, markdown, expected)
        .await?
        .ok_or_else(|| {
            Error::Conflict(format!(
                "{id} was changed by someone else; read it again before saving"
            ))
        })?;
    #[cfg(feature = "scoped_playbooks")]
    if let Some(by) = _by {
        sqlx::query("UPDATE playbook_sources SET description_markdown=$2 WHERE id=$1")
            .bind(id)
            .bind(markdown)
            .execute(&mut *tx)
            .await?;
        crate::library::supervision::edited(&mut tx, id, by, now_ms()).await?;
    }
    if let Some(callees) = callees {
        sqlx::query("UPDATE playbook_sources SET callees=$2 WHERE id=$1")
            .bind(id)
            .bind(Json(callees))
            .execute(&mut *tx)
            .await?;
    }
    if let Some(operation) = operation {
        record_edit(&mut tx, operation, id, &digest, revision).await?;
    }
    tx.commit().await?;
    Ok(revision)
}

/// Marks a registered source deleted: its runs stop, nothing of it is
/// active, and its run history stays. The built-in source is refused.
pub(crate) async fn remove(tx: &mut Transaction<'_, Postgres>, id: &str) -> Result<()> {
    let now = now_ms();
    sqlx::query("UPDATE playbook_sources SET deleted_at_ms=$2 WHERE id=$1 OR parent_source_id=$1")
        .bind(id)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "UPDATE playbook_authoring_runs SET status='superseded',finished_at_ms=$2
         WHERE source_id=$1 AND status='running'",
    )
    .bind(id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE playbook_authoring_runs SET active=FALSE WHERE active AND
        (source_id=$1 OR source_id IN (SELECT id FROM playbook_sources WHERE parent_source_id=$1))",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
