//! Long-running supervisors P5: a Codex supervisor leases its login from the
//! versioned store and writes refreshes back with its session credential,
//! against the same lineage a task attempt of that login writes to.
use super::*;
use aq_server::agent_access::supervisor_conversation::reply::issue_session_credential;

const TTL_MS: u64 = 3_600_000;

/// A running global Codex supervisor session and its session credential.
pub(super) async fn supervisor(c: &Case) -> (Uuid, String) {
    let pool = c.f.db.pool().await;
    let conversation: Uuid = sqlx::query_scalar("UPDATE supervisor_controls c SET enabled=true,approved_by=$1,revision=1,profile='{\"harness\":\"codex\",\"provider\":\"openai\",\"model\":\"gpt-6\",\"reasoning\":\"high\"}' FROM supervisor_conversation_ids i WHERE c.conversation_id=i.conversation_id AND i.project_id IS NULL RETURNING c.conversation_id")
        .bind(c.f.actor).fetch_one(&pool).await.unwrap();
    let instance = Uuid::new_v4();
    sqlx::query("INSERT INTO supervisor_sessions(conversation_id,instance_id,phase,harness,provider,model,reasoning,cli_session_id,started_at_ms,heartbeat_at_ms) VALUES($1,$2,'running','codex','openai','gpt-6','high',$3,1,1) ON CONFLICT(conversation_id) DO UPDATE SET instance_id=EXCLUDED.instance_id,phase=EXCLUDED.phase,harness=EXCLUDED.harness,provider=EXCLUDED.provider")
        .bind(conversation).bind(instance).bind(Uuid::new_v4().to_string()).execute(&pool).await.unwrap();
    let token = issue_session_credential(&pool, conversation, instance, TTL_MS, NOW)
        .await
        .unwrap();
    (conversation, token)
}
async fn supervisor_lease(c: &Case, token: Option<&str>) -> (StatusCode, Option<String>, Vec<u8>) {
    session_post(c, "/v1/supervisor/login".into(), token, b"").await
}
async fn supervisor_refresh(c: &Case, token: &str, base: i64, bytes: &[u8]) -> (StatusCode, Value) {
    let path = format!("/v1/supervisor/login/refresh?base_version={base}");
    let (status, _, body) = session_post(c, path, Some(token), bytes).await;
    (status, accepted(&body))
}
async fn session_update(c: &Case, conversation: Uuid, sql: &str) {
    sqlx::query(sql)
        .bind(conversation)
        .execute(&c.f.db.pool().await)
        .await
        .unwrap();
}
fn lost(version: i64) -> Value {
    json!({"accepted": false, "version": version, "replayed": false})
}

#[tokio::test]
async fn a_codex_supervisor_and_a_task_attempt_share_the_newest_login() {
    let stored = codex_login("acct", NOW as i64);
    let c = setup_open(
        CredentialKind::SubscriptionLogin,
        Some("openai"),
        &stored,
        true,
    )
    .await;
    let (conversation, token) = supervisor(&c).await;
    // The lease is the newest stored version (the configured file, version 0).
    let (status, version, body) = supervisor_lease(&c, Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        (version.as_deref(), body.as_slice()),
        (Some("0"), stored.as_slice())
    );
    // The supervisor's Codex refreshes first: version 1.
    let first = codex_login("acct", NOW as i64 + 5);
    assert_eq!(
        supervisor_refresh(&c, &token, 0, &first).await,
        (StatusCode::OK, ok(1, false))
    );
    // Retrying after a lost response replays the same version, leaving the
    // attempt's view of the shared lineage unchanged.
    assert_eq!(
        supervisor_refresh(&c, &token, 0, &first).await,
        (StatusCode::OK, ok(1, true))
    );
    assert_eq!(rows(&c).await.len(), 1);
    // The attempt still holds version 0: refused with the current version,
    // and its write-back on version 1 is the next version.
    let second = codex_login("acct", NOW as i64 + 9);
    let (status, body) = refresh(&c, &based(&c, 0, &second), &second).await;
    assert_eq!((status, accepted(&body)), (StatusCode::CONFLICT, lost(1)));
    let (status, body) = refresh(&c, &based(&c, 1, &second), &second).await;
    assert_eq!((status, accepted(&body)), (StatusCode::OK, ok(2, false)));
    // The supervisor's next refresh, on version 1, is refused the same way,
    // and its next lease is the attempt's version: neither strands the other.
    let stale = codex_login("acct", NOW as i64 + 12);
    assert_eq!(
        supervisor_refresh(&c, &token, 1, &stale).await,
        (StatusCode::CONFLICT, lost(2))
    );
    let (status, version, body) = supervisor_lease(&c, Some(&token)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (version.as_deref(), body.as_slice()),
        (Some("2"), second.as_slice())
    );
    assert_eq!(rows(&c).await.len(), 2);
    // While the supervisor stops, its last refresh still counts; no lease.
    session_update(
        &c,
        conversation,
        "UPDATE supervisor_controls SET enabled=false WHERE conversation_id=$1",
    )
    .await;
    session_update(
        &c,
        conversation,
        "UPDATE supervisor_sessions SET phase='stopping' WHERE conversation_id=$1",
    )
    .await;
    assert_eq!(
        supervisor_lease(&c, Some(&token)).await.0,
        StatusCode::UNAUTHORIZED
    );
    let last = codex_login("acct", NOW as i64 + 15);
    assert_eq!(
        supervisor_refresh(&c, &token, 2, &last).await,
        (StatusCode::OK, ok(3, false))
    );
    // A revoked session credential is refused.
    session_update(
        &c,
        conversation,
        "UPDATE supervisor_session_credentials SET revoked_at_ms=1 WHERE conversation_id=$1",
    )
    .await;
    let after = codex_login("acct", NOW as i64 + 18);
    assert_eq!(
        supervisor_refresh(&c, &token, 3, &after).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(rows(&c).await.len(), 3);
}

#[tokio::test]
async fn the_supervisor_login_needs_a_session_credential_of_a_codex_supervisor() {
    let stored = codex_login("acct", NOW as i64);
    let c = setup_open(
        CredentialKind::SubscriptionLogin,
        Some("openai"),
        &stored,
        true,
    )
    .await;
    let (conversation, token) = supervisor(&c).await;
    let later = codex_login("acct", NOW as i64 + 5);
    // No credential, a node's credential, or an unknown bearer.
    assert_eq!(supervisor_lease(&c, None).await.0, StatusCode::UNAUTHORIZED);
    for bearer in [c.f.credential.clone(), Uuid::new_v4().to_string()] {
        let (status, version, body) = supervisor_lease(&c, Some(&bearer)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(version.is_none() && !body.windows(4).any(|w| w == b"acct"));
        assert_eq!(
            supervisor_refresh(&c, &bearer, 0, &later).await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    // A credential of an instance that is no longer the session's.
    session_update(
        &c,
        conversation,
        "UPDATE supervisor_sessions SET instance_id=gen_random_uuid() WHERE conversation_id=$1",
    )
    .await;
    assert_eq!(
        supervisor_lease(&c, Some(&token)).await.0,
        StatusCode::UNAUTHORIZED
    );
    // Replace the instance without deleting the session referenced by its
    // retained credentials.
    let (conversation, token) = supervisor(&c).await;
    // A Claude supervisor keeps its token file: no lease and no write-back.
    session_update(&c, conversation, "UPDATE supervisor_sessions SET harness='claude',provider='anthropic' WHERE conversation_id=$1").await;
    assert_eq!(
        supervisor_lease(&c, Some(&token)).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        supervisor_refresh(&c, &token, 0, &later).await.0,
        StatusCode::CONFLICT
    );
    assert!(rows(&c).await.is_empty());
}

#[tokio::test]
async fn a_supervisor_login_must_be_open_to_every_enrolled_node() {
    let stored = codex_login("acct", NOW as i64);
    let c = codex(&stored).await;
    let (_, token) = supervisor(&c).await;
    let (status, version, body) = supervisor_lease(&c, Some(&token)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(version.is_none() && !body.windows(4).any(|w| w == b"acct"));
}
