//! The bound successor worker reads AQ's agent acknowledgment receipt for its
//! issued continuation attachment, so it can send the exact BootstrapAck.
use super::*;
use aq_lifecycle_api::server::{AcknowledgmentQuery, ContinuationAcknowledgment};

/// The `acknowledgment_receipt` AQ recorded on `/v1/agent/waits/ack` for the
/// attachment's admission and continuation, if the agent has acknowledged.
async fn recorded_receipt(
    tx: &mut Transaction<'_, Postgres>,
    attachment: &ContinuationAttachment,
) -> Result<Option<ArtifactRef>> {
    let body: Option<Value> =
        sqlx::query_scalar("SELECT response->'body' FROM agent_wait_acks WHERE admission_id=$1")
            .bind(attachment.admission_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db)?
            .flatten();
    let Some(body) = body else {
        return Ok(None);
    };
    match from_json(body)? {
        aq_lifecycle_api::ResponseBody::ContinuationAcknowledged {
            admission_id,
            continuation,
            acknowledgment_receipt,
        } if admission_id == attachment.admission_id && continuation == attachment.continuation => {
            Ok(Some(acknowledgment_receipt))
        }
        _ => Ok(None),
    }
}

/// Only the node holding the exact current successor binding the attachment
/// was issued to may read the receipt. Before attachment, the handoff
/// successor reads an explicit null.
pub async fn acknowledgment(
    state: &AppState,
    auth: &AuthenticatedNode,
    query: &AcknowledgmentQuery,
) -> Result<ContinuationAcknowledgment> {
    query
        .validate()
        .map_err(|e| AppError::BadRequest(format!("invalid acknowledgment query: {e}")))?;
    let successor = &query.successor;
    crate::delegated_permits::runtime::require_attempts(auth, [successor.attempt_id])?;
    crate::delegated_permits::runtime::require_session(auth, &successor.session)?;
    let mut tx = begin(state).await?;
    let current = current_binding(state, &mut tx, auth.id(), successor.attempt_id).await?;
    if &current != successor {
        return Err(AppError::Forbidden("binding is not current".into()));
    }
    let row = sqlx::query(
        "SELECT intent,attachment,handoff_attempt_id FROM hibernation_suspensions WHERE continuation_id=$1",
    )
    .bind(query.continuation.continuation_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .ok_or_else(|| AppError::NotFound("suspension not found".into()))?;
    let intent: SuspensionIntent = from_json(row.get("intent"))?;
    if intent.continuation != query.continuation {
        return Err(conflict("stale continuation"));
    }
    let attachment: Option<ContinuationAttachment> = row
        .get::<Option<Value>, _>("attachment")
        .map(from_json)
        .transpose()?;
    let handoff: Option<Uuid> = row.get("handoff_attempt_id");
    let acknowledgment_receipt = match attachment {
        Some(attachment) if &attachment.successor == successor => {
            recorded_receipt(&mut tx, &attachment).await?
        }
        None if handoff == Some(successor.attempt_id) => None,
        _ => {
            return Err(AppError::Forbidden(
                "continuation is not attached to this successor".into(),
            ));
        }
    };
    tx.commit().await.map_err(db)?;
    Ok(ContinuationAcknowledgment {
        acknowledgment_receipt,
    })
}

pub(super) async fn route(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::admin_api::ApiJson(query): crate::admin_api::ApiJson<AcknowledgmentQuery>,
) -> Reply<ContinuationAcknowledgment> {
    let node = auth(&state, &headers, Some(query.successor.attempt_id)).await?;
    Ok(no_store(acknowledgment(&state, &node, &query).await?))
}
