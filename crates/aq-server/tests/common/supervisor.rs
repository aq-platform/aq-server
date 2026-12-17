//! Real supervisor generation credential and command request helpers for SQL fixtures.
use aq_server::AppState;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::json;
use tower::ServiceExt;
use uuid::Uuid;

/// Older releases rejected supervisor changes once 4096 receipts accumulated.
pub async fn seed_control_history(pool: &sqlx::PgPool, owner: Uuid) {
    sqlx::query(
        "INSERT INTO supervisor_control_operations(operation_id,actor_id,request,receipt,created_at_ms)
         SELECT gen_random_uuid(),$1,'{}','{}',i FROM generate_series(1,4097) i",
    )
    .bind(owner)
    .execute(pool)
    .await
    .unwrap();
}

/// Issue a real supervisor credential for a synthetic started turn.
pub async fn supervisor_token(
    state: &AppState,
    pool: &sqlx::PgPool,
    project: Option<Uuid>,
) -> String {
    let now = u64::try_from((state.clock)().timestamp_millis()).unwrap();
    session_token(pool, project, now.saturating_sub(1)).await
}

/// Synthetic running session using the same lease issuer as the controller.
pub async fn session_token(pool: &sqlx::PgPool, project: Option<Uuid>, now: u64) -> String {
    let (conversation, instance): (Uuid, Uuid) = sqlx::query_as("UPDATE supervisor_controls c SET enabled=TRUE,profile='{}',approved_by=(SELECT id FROM users WHERE role='owner' ORDER BY id LIMIT 1) FROM supervisor_conversation_ids i WHERE c.conversation_id=i.conversation_id AND i.project_id IS NOT DISTINCT FROM $1 RETURNING c.conversation_id,gen_random_uuid()")
        .bind(project).fetch_one(pool).await.unwrap();
    sqlx::query("INSERT INTO supervisor_sessions(conversation_id,instance_id,phase,harness,provider,model,reasoning,cli_session_id,started_at_ms,heartbeat_at_ms) VALUES($1,$2,'running','codex','openai','fixture','high',$2::text,$3,$3) ON CONFLICT(conversation_id) DO UPDATE SET instance_id=EXCLUDED.instance_id,phase='running',heartbeat_at_ms=EXCLUDED.heartbeat_at_ms")
        .bind(conversation).bind(instance).bind(now as i64).execute(pool).await.unwrap();
    aq_supervisor_control::session::issue_credential(pool, conversation, instance, 60_000, now)
        .await
        .unwrap_or_else(|_| panic!("session credential issuance failed"))
}

pub async fn supervised(
    machine: &axum::Router,
    token: &str,
    command: &str,
    params: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let response = machine
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/commands/{command}"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"params":params}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 262144).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// Supervisor questions can name a task without requesting a worker wait.
pub async fn pending_chat(pool: &sqlx::PgPool, project: Uuid, task: Uuid) {
    sqlx::query(
        "INSERT INTO question_decisions(decision_id,operation_id,project_id,workspace_id,task_id,
          question,question_digest,subject_revision,decision_revision,state,expires_at_ms,
          created_at_ms,options,asked_by,recommended_option_id)
         SELECT gen_random_uuid(),gen_random_uuid(),$1,gen_random_uuid(),$2,
          'Which format?','fixture','1',1,'pending',2000000000000,1,
          '[{\"id\":\"text\"},{\"id\":\"table\"}]',who,'text'
         FROM unnest(ARRAY['global_supervisor','project_supervisor']) who",
    )
    .bind(project)
    .bind(task)
    .execute(pool)
    .await
    .unwrap();
}
