//! The live terminal of a queued attempt: the same disposable byte stream as a
//! hand-started agent's, attached by the worker to the attempt's session-host
//! tmux. Opening or closing it never starts, stops or settles the attempt.
use super::*;
use axum::{
    Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};

pub(super) fn human_routes() -> Router<Service> {
    Router::new()
        .route(
            "/api/attempt-terminals/{id}/terminal/connect",
            post(terminal::connect),
        )
        .route(
            "/api/attempt-terminals/{id}/terminal/live",
            get(stream::browser),
        )
        .layer(DefaultBodyLimit::max(4096))
}
pub(super) fn worker_routes() -> Router<Service> {
    Router::new().route(
        "/v1/worker/attempt-terminals/{id}/terminal-stream",
        get(stream::worker),
    )
}
/// The attempt's node, and whether the attempt still runs there.
pub(super) async fn subject(s: &Service, id: Uuid) -> Result<(Uuid, bool)> {
    let row: Option<(Uuid, bool)> = sqlx::query_as("SELECT a.node_id,a.holds_task AND NOT EXISTS(SELECT 1 FROM execution_attempt_compute c WHERE c.attempt_id=a.attempt_id AND c.released) AND n.revoked_at IS NULL FROM execution_attempts a JOIN nodes n ON n.id=a.node_id WHERE a.attempt_id=$1")
        .bind(id)
        .fetch_optional(&s.pool)
        .await?;
    row.ok_or_else(missing)
}
/// Only the authenticated worker for this exact attempt can advertise a
/// keyboard. Confirm its immutable admitted adapter once per relay, before
/// locking the runtime. Other harnesses keep their existing input policy.
pub(super) async fn antigravity_tui(s: &Service, id: Uuid) -> Result<Option<bool>> {
    if s.subject != Subject::Attempt {
        return Ok(None);
    }
    let rows: Vec<(Option<String>, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT l.launch_manifest#>>'{harness,adapter,digest}', d.body
         FROM profiled_launches l LEFT JOIN LATERAL (
             SELECT CASE WHEN octet_length(a.body)<=2097152 THEN a.body END AS body
             FROM profiled_launch_artifacts x JOIN admission_artifacts a USING(artifact_id)
             WHERE x.attempt_id=l.attempt_id AND a.descriptor->>'kind'='definition'
               AND a.descriptor->'artifact'=l.launch_manifest#>'{harness,adapter}'
             LIMIT 2
         ) d ON true
         WHERE l.attempt_id=$1 AND l.launch_manifest#>>'{harness,harness}'='antigravity'",
    )
    .bind(id)
    .fetch_all(&s.pool)
    .await?;
    Ok(match rows.as_slice() {
        [] => None,
        [(Some(digest), Some(body))] => Some(native_recipe(digest, body)),
        _ => Some(false),
    })
}

fn native_recipe(digest: &str, body: &[u8]) -> bool {
    // Admission pins the exact recipe digest. Do not consult the current
    // node's version or a mutable installation definition after launch.
    #[derive(Deserialize)]
    struct Adapter {
        recipe: aq_session_protocol::ArtifactRef,
    }
    aq_session_protocol::Digest::of(body).as_str() == digest
        && serde_json::from_slice::<Adapter>(body).is_ok_and(|adapter| {
            adapter.recipe.id.as_str() == "aq.antigravity-docker-local-result-local-recipe"
                && adapter.recipe.version.as_str() == "3"
        })
}

/// Only writable viewers count as human control (`HUMAN_CONTROL_SQL`). Best
/// effort: a missed write only shortens the hold by one renewal.
pub(super) async fn controlled(s: &Service, id: Uuid, actor: Uuid) {
    if s.subject != Subject::Attempt {
        return;
    }
    let _ = sqlx::query("INSERT INTO attempt_terminal_viewers(attempt_id,principal,seen_at_ms) VALUES($1,$2,$3) ON CONFLICT(attempt_id) DO UPDATE SET principal=excluded.principal,seen_at_ms=excluded.seen_at_ms")
        .bind(id)
        .bind(actor)
        .bind(now())
        .execute(&s.pool)
        .await;
}
pub(super) async fn released(s: &Service, id: Uuid) {
    if s.subject != Subject::Attempt {
        return;
    }
    let _ = sqlx::query("DELETE FROM attempt_terminal_viewers WHERE attempt_id=$1")
        .bind(id)
        .execute(&s.pool)
        .await;
}

#[test]
fn legacy_or_mismatched_adapters_cannot_enable_antigravity_input() {
    let mut adapter = json!({"recipe":{"id":"aq.antigravity-docker-local-result-local-recipe","version":"3",
        "digest":"d864b114869624c74039bdaaf79ca6071c6d600cdee2c0d3583e473a8d7b026f"}});
    let eligible = |value: &Value| {
        let body = value.to_string();
        native_recipe(
            aq_session_protocol::Digest::of(body.as_bytes()).as_str(),
            body.as_bytes(),
        )
    };
    assert!(eligible(&adapter));
    assert!(!native_recipe("wrong", adapter.to_string().as_bytes()));
    adapter["recipe"]["version"] = json!("2");
    assert!(!eligible(&adapter));
    adapter["recipe"]["version"] = json!("3");
    adapter["recipe"]["id"] = json!("other");
    assert!(!eligible(&adapter));
}
