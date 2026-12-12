//! Temporary, actor-bound chunks that fit the existing AQ command transports.
use super::*;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Upload {
    upload_id: Uuid,
    kind: String,
    byte_offset: u64,
    data_base64: String,
}
pub(super) async fn upload(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Json(request): Json<Upload>,
) -> Result<Json<Value>> {
    if request.upload_id.is_nil()
        || !matches!(request.kind.as_str(), "archive" | "transcript")
        || request.byte_offset > 64 * 1024 * 1024
    {
        return Err(bad("invalid upload identity, kind or offset"));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&request.data_base64)
        .map_err(|_| bad("invalid chunk base64"))?;
    if bytes.is_empty() || bytes.len() > 24576 {
        return Err(bad("chunk must be 1-24576 decoded bytes"));
    }
    let mut tx = lock(&state).await?;
    let actor = actor(user.id);
    sqlx::query("DELETE FROM observation_parser_upload_chunks WHERE recorded_at_ms<$1")
        .bind(now(&state)?.saturating_sub(86_400_000) as i64)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let identity = sqlx::query(
        "SELECT actor,kind FROM observation_parser_upload_chunks WHERE upload_id=$1 LIMIT 1",
    )
    .bind(request.upload_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if let Some(row) = identity
        && (row.get::<Value, _>("actor") != actor || row.get::<String, _>("kind") != request.kind)
    {
        return Err(conflict("upload belongs to another actor or kind"));
    }
    let previous: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT bytes FROM observation_parser_upload_chunks WHERE upload_id=$1 AND byte_offset=$2",
    )
    .bind(request.upload_id)
    .bind(request.byte_offset as i64)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let mut next: i64 = sqlx::query_scalar("SELECT COALESCE(max(byte_offset+octet_length(bytes)),0)::BIGINT FROM observation_parser_upload_chunks WHERE upload_id=$1")
        .bind(request.upload_id).fetch_one(&mut *tx).await.map_err(db)?;
    if let Some(previous) = previous {
        if previous != bytes {
            return Err(conflict("upload offset reused with different bytes"));
        }
    } else {
        if request.byte_offset != next as u64 || next + bytes.len() as i64 > 64 * 1024 * 1024 {
            return Err(conflict("upload offset is not the next bounded offset"));
        }
        let retained: i64 = sqlx::query_scalar("SELECT COALESCE(sum(octet_length(bytes)),0)::BIGINT FROM observation_parser_upload_chunks").fetch_one(&mut *tx).await.map_err(db)?;
        if retained + bytes.len() as i64 > 256 * 1024 * 1024 {
            return Err(conflict("parser upload staging quota exhausted"));
        }
        sqlx::query("INSERT INTO observation_parser_upload_chunks(upload_id,byte_offset,actor,kind,bytes,recorded_at_ms) VALUES($1,$2,$3,$4,$5,$6)")
            .bind(request.upload_id).bind(request.byte_offset as i64).bind(&actor).bind(&request.kind).bind(&bytes).bind(now(&state)? as i64).execute(&mut *tx).await.map_err(db)?;
        next += bytes.len() as i64;
    }
    tx.commit().await.map_err(db)?;
    Ok(Json(
        json!({"upload_id":request.upload_id,"next_offset":next}),
    ))
}
pub(super) async fn staged(
    conn: &mut sqlx::PgConnection,
    id: Uuid,
    actor: &Value,
    kind: &str,
) -> Result<Vec<u8>> {
    let rows = sqlx::query("SELECT actor,kind,byte_offset,bytes FROM observation_parser_upload_chunks WHERE upload_id=$1 ORDER BY byte_offset")
        .bind(id).fetch_all(conn).await.map_err(db)?;
    let mut bytes = Vec::new();
    for row in rows {
        if row.get::<Value, _>("actor") != *actor
            || row.get::<String, _>("kind") != kind
            || row.get::<i64, _>("byte_offset") != bytes.len() as i64
        {
            return Err(conflict("upload actor, kind or byte sequence mismatch"));
        }
        bytes.extend(row.get::<Vec<u8>, _>("bytes"));
    }
    if bytes.is_empty() {
        return Err(bad("upload is absent, consumed or expired"));
    }
    Ok(bytes)
}
pub(super) async fn consume(
    conn: &mut sqlx::PgConnection,
    upload: Option<Uuid>,
    actor: &Value,
) -> Result<()> {
    if let Some(id) = upload {
        sqlx::query("DELETE FROM observation_parser_upload_chunks WHERE upload_id=$1 AND actor=$2")
            .bind(id)
            .bind(actor)
            .execute(conn)
            .await
            .map_err(db)?;
    }
    Ok(())
}
