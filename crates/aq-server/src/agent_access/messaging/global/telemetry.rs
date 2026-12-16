//! Read the same conversation timeline for an owner or a scoped supervisor.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Page {
    session_id: Option<Uuid>,
    after_sequence: Option<i64>,
    through_sequence: Option<i64>,
    from_ms: Option<i64>,
    until_ms: Option<i64>,
    limit: Option<u32>,
}

pub(super) async fn for_owner(
    Extension(service): Extension<Arc<Service>>,
    RequireOwner(user): RequireOwner,
    Path(conversation): Path<Uuid>,
    Query(page): Query<Page>,
) -> Result<Json<Value>> {
    let mut tx = service.tx().await?;
    owner(&mut tx, &user).await?;
    read(tx, conversation, None, page).await
}

pub(super) async fn for_supervisor(
    State(state): State<AppState>,
    Extension(service): Extension<Arc<Service>>,
    headers: axum::http::HeaderMap,
    Path(conversation): Path<Uuid>,
    Query(page): Query<Page>,
) -> Result<Json<Value>> {
    let mut tx = service.tx().await?;
    let principal = reply::authenticate_in_transaction(
        &service.pool,
        &mut tx,
        reply::bearer(&headers)?,
        "graph.read",
        stamp(&state)?,
    )
    .await?;
    read(tx, conversation, principal.project_id, page).await
}

async fn read(
    mut tx: Transaction<'_, Postgres>,
    conversation: Uuid,
    scope: Option<Uuid>,
    page: Page,
) -> Result<Json<Value>> {
    let limit = page.limit.unwrap_or(50);
    let after = page.after_sequence.unwrap_or(0);
    if !(1..=100).contains(&limit)
        || [page.from_ms, page.until_ms, page.through_sequence]
            .into_iter()
            .flatten()
            .any(|v| v < 0)
        || after < 0
        || page.through_sequence.is_some_and(|end| end < after)
        || matches!((page.from_ms, page.until_ms), (Some(from), Some(until)) if until <= from)
    {
        return Err(AppError::BadRequest(
            "invalid supervisor telemetry page or window".into(),
        ));
    }
    let (session, project): (Uuid, Option<Uuid>) = sqlx::query_as(
        "SELECT c.session_id,i.project_id FROM supervisor_conversation_ids i
         JOIN supervisor_controls c USING(conversation_id) WHERE i.conversation_id=$1",
    )
    .bind(conversation)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .ok_or_else(missing)?;
    if scope.is_some() && scope != project {
        return Err(AppError::Forbidden(
            "supervisor telemetry is limited to conversations in the caller's project".into(),
        ));
    }
    if page.session_id.is_some_and(|id| id != session) {
        return Err(missing());
    }

    let mut events = sqlx::query_scalar::<_, Value>(
        "SELECT jsonb_build_object('sequence',sequence,'instance_id',instance_id,'at_ms',at_ms,
                                  'kind',kind,'detail',detail,'cause_at_ms',
             CASE WHEN kind='wake_throttled' THEN detail->'cause_at_ms'
                  WHEN kind='wake_ready' THEN (
                    SELECT message->'cause_at_ms'
                    FROM jsonb_array_elements(detail->'messages') AS message
                    WHERE message->'message_id'=detail->'wake_id' LIMIT 1)
             END)
         FROM supervisor_telemetry WHERE conversation_id=$1 AND sequence>$2
          AND ($3::bigint IS NULL OR sequence<=$3)
          AND ($4::bigint IS NULL OR at_ms>=$4) AND ($5::bigint IS NULL OR at_ms<$5)
         ORDER BY sequence LIMIT $6",
    )
    .bind(conversation)
    .bind(after)
    .bind(page.through_sequence)
    .bind(page.from_ms)
    .bind(page.until_ms)
    .bind(i64::from(limit) + 1)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    let has_more = events.len() > limit as usize;
    events.truncate(limit as usize);
    let next = events.last().and_then(|event| event["sequence"].as_i64());
    Ok(Json(
        json!({"api_version":1,"conversation_id":conversation,"session_id":session,
                   "events":events,"has_more":has_more,"next_after_sequence":next}),
    ))
}
