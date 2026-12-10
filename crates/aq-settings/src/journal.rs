//! Rolling settings journal. Backends with a SQL transaction record the receipt
//! before committing their write, so a retry cannot observe a partial success.
use crate::{Access, Class, Error, Receipt, WriteRequest};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

pub const JOURNAL_KEY: &str = "global.settings_journal";
const VALUE_BYTES: usize = 16 * 1024;
const PAGE_SIZE: i64 = 100;

pub const fn default_kept() -> u32 {
    5000
}

/// The kept count, `global.store_limits.settings_journal_kept`, for backends
/// outside the role store. A store that never saved its limits keeps the default.
pub async fn kept(conn: &mut PgConnection) -> Result<u32, sqlx::Error> {
    let kept: Option<i64> = sqlx::query_scalar(
        "SELECT (limits->>'settings_journal_kept')::bigint FROM role_settings WHERE singleton",
    )
    .fetch_optional(conn)
    .await?
    .flatten();
    Ok(kept
        .and_then(|kept| u32::try_from(kept).ok())
        .unwrap_or(default_kept()))
}

fn digest(value: &Value) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(value.to_string())))
}

pub fn request_digest(request: &WriteRequest<'_>) -> String {
    digest(&json!({
        "caller_kind": request.actor.kind(), "caller_id": request.actor.id,
        "project_id": request.actor.project(), "key": request.set.key,
        "expected_revision": request.set.expected_revision, "value": request.set.value,
        "reason": request.set.reason,
    }))
}

/// Serialize a settings operation across all its possible backends.
pub async fn lock_operation(conn: &mut PgConnection, operation_id: Uuid) -> Result<(), Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 140762))")
        .bind(operation_id)
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn record_project(
    conn: &mut PgConnection,
    request: &WriteRequest<'_>,
    request_digest: &str,
    receipt: &Receipt,
    changed: &[String],
) -> Result<(), Error> {
    let kept: Option<i64> = sqlx::query_scalar(
        "SELECT (limits->>'settings_journal_kept')::bigint FROM role_settings WHERE singleton",
    )
    .fetch_one(&mut *conn)
    .await?;
    let kept = kept
        .and_then(|kept| u32::try_from(kept).ok())
        .unwrap_or_else(default_kept);
    record(conn, request, request_digest, receipt, changed, kept).await?;
    Ok(())
}

pub async fn replay(
    conn: &mut PgConnection,
    operation_id: Uuid,
    request_digest: &str,
) -> Result<Option<Receipt>, Error> {
    let row = sqlx::query("SELECT key,unit,previous_revision,revision,digest,request_digest FROM settings_journal WHERE operation_id=$1")
        .bind(operation_id).fetch_optional(conn).await?;
    row.map(|row| {
        if row.get::<String, _>("request_digest") != request_digest {
            return Err(Error::Conflict(operation_id));
        }
        Ok(Receipt {
            key: row.get("key"),
            unit: row.get("unit"),
            previous_revision: row.get("previous_revision"),
            revision: row.get("revision"),
            digest: row.get("digest"),
            replayed: true,
        })
    })
    .transpose()
}

pub async fn record(
    conn: &mut PgConnection,
    request: &WriteRequest<'_>,
    request_digest: &str,
    receipt: &Receipt,
    changed: &[String],
    kept: u32,
) -> Result<(), sqlx::Error> {
    let value = &request.set.value;
    let kept_value = (request.member.pattern.class != Class::Secret
        && value.to_string().len() <= VALUE_BYTES
        && !value.is_null())
    .then_some(value);
    sqlx::query(
        "INSERT INTO settings_journal (
            recorded_at_ms,caller_kind,caller_id,on_behalf_of,project_id,key,unit,operation_id,
            reason,previous_revision,revision,changed_fields,value_digest,value,request_digest,digest
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)",
    )
    .bind(request.now_ms).bind(request.actor.kind()).bind(request.actor.id)
    .bind(request.actor.on_behalf_of).bind(request.actor.project()).bind(&receipt.key)
    .bind(&receipt.unit).bind(request.set.operation_id).bind(&request.set.reason)
    .bind(&receipt.previous_revision).bind(&receipt.revision).bind(changed).bind(digest(value))
    .bind(kept_value).bind(request_digest).bind(&receipt.digest)
    .execute(&mut *conn).await?;
    sqlx::query(
        "DELETE FROM settings_journal WHERE entry_id <= (
            SELECT entry_id FROM settings_journal ORDER BY entry_id DESC OFFSET $1 LIMIT 1
        )",
    )
    .bind(i64::from(kept))
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn revision(pool: &PgPool) -> Result<String, Error> {
    let latest: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(entry_id),0) FROM settings_journal")
        .fetch_one(pool)
        .await?;
    Ok(latest.to_string())
}

pub async fn page(pool: &PgPool, after: Option<i64>, access: Access) -> Result<Value, Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let revision: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(entry_id),0) FROM settings_journal")
            .fetch_one(&mut *tx)
            .await?;
    let mut rows: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(entry) FROM (
            SELECT entry_id::text,recorded_at_ms,caller_kind,caller_id,on_behalf_of,project_id,
                   key,unit,operation_id,reason,previous_revision,revision,changed_fields,value_digest,value
            FROM settings_journal WHERE ($1::bigint IS NULL OR entry_id < $1)
            ORDER BY settings_journal.entry_id DESC LIMIT $2
        ) entry",
    ).bind(after).bind(PAGE_SIZE + 1).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let next_after = if rows.len() > PAGE_SIZE as usize {
        rows.pop();
        rows.last().and_then(|row| row["entry_id"].as_str())
    } else {
        None
    };
    Ok(json!({
        "key": JOURNAL_KEY, "unit": JOURNAL_KEY, "revision": revision.to_string(),
        "class": Class::ReadOnly, "access": access, "value": rows, "next_after": next_after,
    }))
}
