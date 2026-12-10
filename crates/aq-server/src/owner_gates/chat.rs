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
        .route("/api/human/owner-decisions/{decision}", get(show))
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
    let mut items: Vec<_> = decisions
        .iter()
        .map(|d| {
            json!({
                "decision_id": d.id, "revision": REVISION, "kind": Kind::Startup.as_str(),
                "task_id": d.task_id, "task_version": d.task_version, "project_id": d.project_id,
                "gate": d.kind, "prompt": d.description(),
                "choices": choice_list(&choices::startup()),
                "link": escalation::link(&state, d.id),
            })
        })
        .collect();
    let questions: Vec<(Uuid, i64, Option<Uuid>, Uuid, Value, String)> = sqlx::query_as(
        "SELECT e.decision_id,e.revision,e.task_id,e.project_id,e.choices,e.content
         FROM owner_decision_escalations e
         JOIN question_decisions q ON q.decision_id=e.decision_id AND q.state='pending'
           AND q.decision_revision=e.revision AND q.project_id=e.project_id AND q.expires_at_ms>$2
         JOIN project_execution_bindings p ON p.project_id=e.project_id
           AND p.binding @> '{\"enabled\":true}'
         JOIN supervisor_conversation_ids c ON c.conversation_id=$1
           AND (c.project_id IS NULL OR c.project_id=e.project_id)
         WHERE e.subject_kind='question'
         ORDER BY e.created_at_ms,e.decision_id LIMIT 100",
    )
    .bind(conversation)
    .bind((state.clock)().timestamp_millis())
    .fetch_all(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    for (id, revision, task, project, choices, content) in questions {
        let choices: Vec<String> =
            serde_json::from_value(choices).map_err(|_| AppError::Internal)?;
        items.push(json!({
            "decision_id": id, "revision": revision, "kind": Kind::Question.as_str(),
            "task_id": task, "project_id": project, "gate": "owner_question", "prompt": content,
            "choices": choice_list(&choices::creator(&choices)),
            "link": escalation::link(&state, id),
        }));
    }
    Ok(Json(json!({"items":items})))
}

fn choice_list(items: &[Item]) -> Vec<Value> {
    items
        .iter()
        .map(|item| json!({"id":item.code,"label":item.label}))
        .collect()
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
    let bound: Option<String> = sqlx::query_scalar(
        "SELECT 'startup' FROM owner_gate_decisions d JOIN supervisor_conversation_ids c
           ON c.conversation_id=$1 AND (c.project_id IS NULL OR c.project_id=d.project_id)
           WHERE d.id=$2
         UNION ALL
         SELECT 'question' FROM owner_decision_escalations e JOIN supervisor_conversation_ids c
           ON c.conversation_id=$1 AND (c.project_id IS NULL OR c.project_id=e.project_id)
           WHERE e.decision_id=$2 AND e.subject_kind='question'
         LIMIT 1",
    )
    .bind(conversation)
    .bind(decision)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    let kind = bound
        .as_deref()
        .and_then(Kind::parse)
        .ok_or_else(not_found)?;
    let reply = Reply {
        source: "chat",
        event: &body.operation_id.to_string(),
        kind,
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
    Ok(Json(receipt.committed(&state).await))
}

/// The decision behind an escalation link: its kind, the revision an answer
/// names, whether it is open, the choices and the Discord prompt, if any.
/// Supervisors read it through the owner bridge; answering stays the owner's.
async fn show(
    State(state): State<AppState>,
    RequireOwner(owner): RequireOwner,
    Path(decision): Path<Uuid>,
) -> Result<Json<Value>> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    current_owner(&mut tx, owner.id).await?;
    let now = (state.clock)().timestamp_millis();
    let startup: Option<Decision> =
        sqlx::query_as("SELECT * FROM owner_gate_decisions WHERE id=$1")
            .bind(decision)
            .fetch_optional(&mut *tx)
            .await
            .map_err(crate::error::db)?;
    let mut view = if let Some(d) = startup {
        let open: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM task_offer_refusals r
               JOIN project_execution_bindings p ON p.project_id=r.project_id
                 AND p.revision=$3 AND p.binding @> '{\"enabled\":true}'
               WHERE r.owner_gate_decision=$1 AND r.task_id=$2)
             AND NOT EXISTS(SELECT 1 FROM owner_gate_replies WHERE decision_id=$1
               AND disposition IN ('released','kept'))",
        )
        .bind(d.id)
        .bind(d.task_id)
        .bind(d.project_revision)
        .fetch_one(&mut *tx)
        .await
        .map_err(crate::error::db)?;
        json!({
            "decision_id": d.id, "kind": Kind::Startup.as_str(), "revision": REVISION,
            "open": open, "project_id": d.project_id, "task_id": d.task_id,
            "task_version": d.task_version, "prompt": d.description(),
            "choices": choice_list(&choices::startup()),
        })
    } else {
        let row: (Uuid, Option<Uuid>, i64, bool) = sqlx::query_as(
            "SELECT project_id,task_id,decision_revision,state='pending' AND expires_at_ms>$2
             FROM question_decisions WHERE decision_id=$1",
        )
        .bind(decision)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await
        .map_err(crate::error::db)?
        .ok_or_else(not_found)?;
        let (project, task, revision, open) = row;
        let escalated: Option<(Value, String)> = sqlx::query_as(
            "SELECT choices,content FROM owner_decision_escalations
             WHERE decision_id=$1 ORDER BY revision DESC LIMIT 1",
        )
        .bind(decision)
        .fetch_optional(&mut *tx)
        .await
        .map_err(crate::error::db)?;
        let (choices, prompt) = match escalated {
            Some((choices, prompt)) => {
                let choices: Vec<String> =
                    serde_json::from_value(choices).map_err(|_| AppError::Internal)?;
                (choice_list(&choices::creator(&choices)), Some(prompt))
            }
            None => (Vec::new(), None),
        };
        json!({
            "decision_id": decision, "kind": Kind::Question.as_str(), "revision": revision,
            "open": open, "project_id": project, "task_id": task, "prompt": prompt,
            "choices": choices,
            "question": format!("/api/questions/decisions/{decision}"),
        })
    };
    // The prompt names the revision it was sent at; an answer advances it.
    let discord: Option<String> = sqlx::query_scalar(
        "SELECT message_id FROM owner_gate_discord_prompts WHERE decision_id=$1
         ORDER BY revision DESC,message_id LIMIT 1",
    )
    .bind(decision)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    let failures: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(failures),0)::bigint FROM owner_decision_prompt_failures WHERE decision_id=$1",
    )
    .bind(decision)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    let outcome: Option<(String, String)> = sqlx::query_as(
        "SELECT disposition,acknowledgment FROM owner_gate_replies WHERE decision_id=$1
           AND disposition IN ('released','kept','answered')",
    )
    .bind(decision)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    view["discord_message_id"] = json!(discord);
    view["delivery_failures"] = json!(failures);
    view["outcome"] = json!(outcome.map(|(d, a)| json!({"disposition":d,"acknowledgment":a})));
    Ok(Json(view))
}
