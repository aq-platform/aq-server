use super::*;
use crate::authz::RequireOwner;
use axum::{
    Json, Router,
    extract::{Path, Request, State},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/human/conversations/{conversation}/decisions",
            get(list),
        )
        .route(
            "/api/human/conversations/{conversation}/decisions/{decision}/reply",
            post(answer),
        )
        .route_layer(middleware::from_fn(direct_owner))
}

async fn direct_owner(request: Request, next: Next) -> Response {
    if aq_supervisor_control::read::delegated(request.extensions()).is_some() {
        return denied().into_response();
    }
    next.run(request).await
}

async fn list(
    State(state): State<AppState>,
    RequireOwner(owner): RequireOwner,
    Path(conversation): Path<Uuid>,
) -> Result<Json<Value>> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    if current_owner(&mut tx, owner.id).await? != owner {
        return Err(denied());
    }
    aq_supervisor_control::definition(&mut tx, Some(conversation), false)
        .await
        .map_err(crate::error::db)?;
    let decisions: Vec<Decision> = sqlx::query_as(
        "SELECT d.* FROM owner_gate_decisions d
         JOIN task_offer_refusals r ON r.owner_gate_decision=d.id
         JOIN project_execution_bindings p ON p.project_id=d.project_id
           AND p.revision=d.project_revision AND p.binding @> '{\"enabled\":true}'
         JOIN supervisor_conversation_ids c ON c.conversation_id=$1
           AND (c.project_id IS NULL OR c.project_id=d.project_id)
         WHERE NOT EXISTS(SELECT 1 FROM owner_gate_replies a WHERE a.decision_id=d.id
           AND a.disposition IN ('released','kept'))
         ORDER BY d.created_at_ms,d.id LIMIT 100",
    )
    .bind(conversation)
    .fetch_all(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    let items: Vec<_> = decisions.iter().map(|d| json!({
        "decision_id": d.id, "revision": REVISION, "task_id": d.task_id,
        "task_version": d.task_version, "project_id": d.project_id,
        "gate": d.kind, "prompt": d.description(),
        "choices": Choice::ALL.map(|choice| json!({"id":choice.code(),"label":choice.label()})),
    })).collect();
    Ok(Json(json!({"items":items})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatReply {
    operation_id: Uuid,
    expected_revision: i64,
    text: String,
}

async fn answer(
    State(state): State<AppState>,
    RequireOwner(owner): RequireOwner,
    Path((conversation, decision)): Path<(Uuid, Uuid)>,
    Json(body): Json<ChatReply>,
) -> Result<Json<Receipt>> {
    if body.operation_id.is_nil()
        || body.expected_revision < 1
        || body.text.trim().is_empty()
        || body.text.len() > 2048
        || body.text.contains('\0')
    {
        return Err(AppError::BadRequest("invalid owner decision reply".into()));
    }
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    if current_owner(&mut tx, owner.id).await? != owner {
        return Err(denied());
    }
    let bound: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM owner_gate_decisions d JOIN supervisor_conversation_ids c
         ON c.conversation_id=$1 AND (c.project_id IS NULL OR c.project_id=d.project_id)
         WHERE d.id=$2)",
    )
    .bind(conversation)
    .bind(decision)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    if !bound {
        return Err(not_found());
    }
    let reply = Reply {
        source: "chat",
        event: &body.operation_id.to_string(),
        decision,
        revision: body.expected_revision,
        origin: json!({"conversation_id": conversation}),
        answer: Answer::Text(&body.text),
    };
    let receipt = apply(
        &state,
        &mut tx,
        &owner,
        reply,
        (state.clock)().timestamp_millis(),
    )
    .await?;
    tx.commit().await.map_err(crate::error::db)?;
    Ok(Json(receipt))
}
