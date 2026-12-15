//! The records, their limits and the generated definitions in PostgreSQL
//! (migration `provider_records`). Callers hold the transaction.
use crate::{Error, GeneratedDefinition, Record, Spec};
use aq_intelligence_config::CredentialConfig;
use aq_selection::ArtifactRef;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Row, types::Json};
use uuid::Uuid;

/// The owner's limits (setting `global.provider_limits`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// Records, enabled or not. A record's credential stays in the registry,
    /// which holds at most 32 credentials with the configured ones.
    pub max_records: u32,
    /// Machines one record lists.
    pub max_machines: u32,
    #[serde(default = "default_login_max_bytes")]
    pub login_max_bytes: u32,
}
fn default_login_max_bytes() -> u32 {
    65536
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_records: 16,
            max_machines: 64,
            login_max_bytes: default_login_max_bytes(),
        }
    }
}
impl Limits {
    pub const MAX_RECORDS: u32 = 32;
    pub const MAX_MACHINES: u32 = 256;
    pub fn validate(&self) -> Result<(), Error> {
        if !(1..=Self::MAX_RECORDS).contains(&self.max_records)
            || !(1..=Self::MAX_MACHINES).contains(&self.max_machines)
            || !(1..=65536).contains(&self.login_max_bytes)
        {
            return Err(Error::Invalid(format!(
                "max_records must be 1 to {}, max_machines 1 to {}, and login_max_bytes 1 to 65536",
                Self::MAX_RECORDS,
                Self::MAX_MACHINES
            )));
        }
        Ok(())
    }
}

/// Whether the store has the records table (a prefix test fixture has not).
pub async fn present(conn: &mut PgConnection) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT to_regclass('provider_records') IS NOT NULL")
        .fetch_one(conn)
        .await
}

fn record(row: &sqlx::postgres::PgRow) -> sqlx::Result<Record> {
    let spec: Spec = serde_json::from_value(row.try_get("spec")?)
        .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
    Ok(Record {
        id: row.try_get("record_id")?,
        sequence: row.try_get::<i64, _>("sequence")? as u64,
        spec,
        enabled: row.try_get("enabled")?,
        imported_credential: row
            .try_get::<Option<Json<CredentialConfig>>, _>("imported_credential")?
            .map(|Json(credential)| credential),
    })
}

/// Every record, in creation order.
pub async fn load(conn: &mut PgConnection) -> sqlx::Result<Vec<Record>> {
    if !present(&mut *conn).await? {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT record_id,sequence,spec,enabled,imported_credential FROM provider_records ORDER BY sequence",
    )
    .fetch_all(conn)
    .await?;
    rows.iter().map(record).collect()
}

/// The record switches and the exact profiles of cutover credentials.
pub async fn switches(
    conn: &mut PgConnection,
) -> sqlx::Result<Vec<(Uuid, Option<Json<ArtifactRef>>, bool)>> {
    if !present(&mut *conn).await? {
        return Ok(Vec::new());
    }
    sqlx::query_as(
        "SELECT record_id,imported_credential->'credential'->'profile',enabled FROM provider_records",
    )
    .fetch_all(conn)
    .await
}

pub async fn limits(conn: &mut PgConnection) -> sqlx::Result<(i64, Limits)> {
    let row = sqlx::query(
        "SELECT revision,max_records,max_machines,login_max_bytes FROM provider_record_settings WHERE singleton",
    )
    .fetch_one(conn)
    .await?;
    Ok((
        row.try_get("revision")?,
        Limits {
            max_records: row.try_get::<i32, _>("max_records")? as u32,
            max_machines: row.try_get::<i32, _>("max_machines")? as u32,
            login_max_bytes: row.try_get::<i32, _>("login_max_bytes")? as u32,
        },
    ))
}

/// Replaces the limits when `expected` is the current revision; the new
/// revision, or `None` when another write came first.
pub async fn set_limits(
    conn: &mut PgConnection,
    expected: i64,
    limits: &Limits,
) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar(
        "UPDATE provider_record_settings SET revision=revision+1,max_records=$2,max_machines=$3,login_max_bytes=$4 WHERE singleton AND revision=$1 RETURNING revision",
    )
    .bind(expected)
    .bind(limits.max_records as i32)
    .bind(limits.max_machines as i32)
    .bind(limits.login_max_bytes as i32)
    .fetch_optional(conn)
    .await
}

/// Stores a new record after the newest one.
pub async fn insert(
    conn: &mut PgConnection,
    id: Uuid,
    spec: &Spec,
    imported: Option<(&CredentialConfig, bool)>,
    now_ms: i64,
) -> sqlx::Result<Record> {
    let value = serde_json::to_value(spec).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    let (credential, enabled) =
        imported.map_or((None, true), |(c, enabled)| (Some(Json(c)), enabled));
    let row = sqlx::query(
        "INSERT INTO provider_records(record_id,sequence,provider,credential_kind,account_reference,endpoint_reference,spec,enabled,created_at_ms,updated_at_ms,imported_credential) \
         VALUES($1,(SELECT COALESCE(max(sequence),0)+1 FROM provider_records),$2,$3,$4,$5,$6,$7,$8,$8,$9) \
         RETURNING record_id,sequence,spec,enabled,imported_credential",
    )
    .bind(id)
    .bind(&spec.provider)
    .bind(&spec.credential_kind)
    .bind(&spec.account_reference)
    .bind(&spec.endpoint_reference)
    .bind(value)
    .bind(enabled)
    .bind(now_ms)
    .bind(credential)
    .fetch_one(conn)
    .await?;
    record(&row)
}

/// The record with the same account and endpoint of the same provider.
pub async fn find_account(conn: &mut PgConnection, spec: &Spec) -> sqlx::Result<Option<Record>> {
    let row = sqlx::query(
        "SELECT record_id,sequence,spec,enabled,imported_credential FROM provider_records WHERE provider=$1 AND account_reference=$2 AND endpoint_reference=$3",
    )
    .bind(&spec.provider)
    .bind(&spec.account_reference)
    .bind(&spec.endpoint_reference)
    .fetch_optional(conn)
    .await?;
    row.as_ref().map(record).transpose()
}

pub async fn get(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<Option<Record>> {
    let row = sqlx::query(
        "SELECT record_id,sequence,spec,enabled,imported_credential FROM provider_records WHERE record_id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?;
    row.as_ref().map(record).transpose()
}

pub async fn set_enabled(
    conn: &mut PgConnection,
    id: Uuid,
    enabled: bool,
    now_ms: i64,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE provider_records SET enabled=$2,updated_at_ms=$3 WHERE record_id=$1")
        .bind(id)
        .bind(enabled)
        .bind(now_ms)
        .execute(conn)
        .await?;
    Ok(())
}

/// Keeps generated bodies. One (id, version) has one body: the version is
/// derived from the bytes, so a stored row with other bytes is a defect.
pub async fn retain(
    conn: &mut PgConnection,
    definitions: &[GeneratedDefinition],
    now_ms: i64,
) -> sqlx::Result<()> {
    for d in definitions {
        let stored: String = sqlx::query_scalar(
            "INSERT INTO provider_generated_definitions(artifact_id,version,digest,body,created_at_ms) VALUES($1,$2,$3,$4,$5) \
             ON CONFLICT(artifact_id,version) DO UPDATE SET artifact_id=excluded.artifact_id RETURNING digest",
        )
        .bind(d.artifact.id.as_str())
        .bind(d.artifact.version.as_str())
        .bind(d.artifact.digest.as_str())
        .bind(&d.body)
        .bind(now_ms)
        .fetch_one(&mut *conn)
        .await?;
        if stored != d.artifact.digest.as_str() {
            return Err(sqlx::Error::Protocol(format!(
                "generated definition {}@{} has other stored bytes",
                d.artifact.id.as_str(),
                d.artifact.version.as_str()
            )));
        }
    }
    Ok(())
}

/// A stored generated definition by exact reference.
pub async fn definition(
    conn: &mut PgConnection,
    id: &str,
    version: &str,
) -> sqlx::Result<Option<(String, String)>> {
    let row = sqlx::query(
        "SELECT digest,body FROM provider_generated_definitions WHERE artifact_id=$1 AND version=$2",
    )
    .bind(id)
    .bind(version)
    .fetch_optional(conn)
    .await?;
    row.map(|r| Ok((r.try_get("digest")?, r.try_get("body")?)))
        .transpose()
}

/// Idempotent replay of an owner operation.
pub async fn replay(
    conn: &mut PgConnection,
    actor: Uuid,
    operation: Uuid,
) -> sqlx::Result<Option<(String, serde_json::Value)>> {
    let row = sqlx::query(
        "SELECT payload_digest,response FROM provider_record_operations WHERE actor_id=$1 AND operation_id=$2",
    )
    .bind(actor)
    .bind(operation)
    .fetch_optional(conn)
    .await?;
    row.map(|r| Ok((r.try_get("payload_digest")?, r.try_get("response")?)))
        .transpose()
}

pub async fn record_operation(
    conn: &mut PgConnection,
    (actor, operation): (Uuid, Uuid),
    digest: &str,
    response: &serde_json::Value,
    now_ms: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO provider_record_operations(actor_id,operation_id,payload_digest,response,created_at_ms) VALUES($1,$2,$3,$4,$5)",
    )
    .bind(actor)
    .bind(operation)
    .bind(digest)
    .bind(response)
    .bind(now_ms)
    .execute(conn)
    .await?;
    Ok(())
}
