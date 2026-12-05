//! `provider.credential.reload`: a login the owner's CLI rotated reaches the
//! stored lineage without a server restart, a provider refusal is a typed
//! `needs_reload` state, and AQ's and the CLI's rotations no longer strand
//! each other. Login bytes are synthetic and must never appear in a response.
use super::*;

fn identity(c: &Case) -> String {
    aq_server::profiled_execution::login_refresh::identity(&c.f.selection.choice.credential_profile)
}
fn source(c: &Case) -> std::path::PathBuf {
    c._dir.path().join("provider")
}
/// What the owner's CLI does: replaces the configured login file.
fn cli_writes(c: &Case, login: &[u8]) {
    let path = source(c);
    std::fs::write(&path, login).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
}
async fn command(c: &Case, path: &str, body: Value) -> (StatusCode, String) {
    let response = post(
        aq_server::build_admin_router(c.f.state.clone()),
        path,
        body,
        None,
    )
    .await;
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap())
}
async fn reload(c: &Case, operation: Uuid) -> (StatusCode, String) {
    let body = json!({"operation_id": operation, "credential": identity(c),
        "revision": c.f.selection.credential_revision});
    command(c, "/api/provider-credentials/reload", body).await
}
async fn reject(c: &Case, message: &str) -> (StatusCode, String) {
    let body = json!({"credential": identity(c), "revision": c.f.selection.credential_revision,
        "provider_message": message});
    command(c, "/api/provider-credentials/rejected", body).await
}
async fn accounts(c: &Case) -> (String, Value) {
    let response = aq_server::build_admin_router(c.f.state.clone())
        .oneshot(
            Request::get("/api/human/provider-accounts")
                .header("x-aq-dev-email", "owner@localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = String::from_utf8(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    let value = serde_json::from_str(&text).unwrap();
    (text, value)
}
fn assert_no_login(text: &str, logins: &[&[u8]]) {
    for login in logins {
        let login = String::from_utf8_lossy(login);
        let token = login.split("refresh_token\":\"").nth(1).unwrap();
        let token = token.split('"').next().unwrap();
        assert!(!text.contains(token), "a refresh token leaked: {text}");
    }
    for word in ["refresh_token", "access_token", "id_token", "auth.json"] {
        assert!(!text.contains(word), "{word} leaked: {text}");
    }
}

#[tokio::test]
async fn reload_stores_a_login_the_cli_rotated_without_a_restart() {
    let stored = codex_login("acct", NOW as i64);
    let c = codex(&stored).await;
    let id = session(&c, c.f.node.node_id, "running", true).await;
    assert_eq!(lease(&c, id).await.0, StatusCode::OK);
    // The CLI refreshes: the configured file no longer matches the one AQ
    // loaded, and a lease from it is refused (the incident).
    let rotated = codex_login("acct", NOW as i64 + 5);
    cli_writes(&c, &rotated);
    assert_eq!(lease(&c, id).await.0, StatusCode::CONFLICT);
    let op = Uuid::new_v4();
    let (status, first) = reload(&c, op).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let first: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(
        (&first["status"], &first["version"]),
        (&json!("reloaded"), &json!(1))
    );
    let (status, version, body) = lease(&c, id).await;
    assert_eq!(
        (status, version.as_deref(), body.as_slice()),
        (StatusCode::OK, Some("1"), rotated.as_slice())
    );
    let written = rows(&c).await;
    assert_eq!((written.len(), written[0].1.as_str()), (1, "operator"));
    // The same operation replays its response; other content under it conflicts.
    let (status, again) = reload(&c, op).await;
    assert_eq!(
        (status, serde_json::from_str::<Value>(&again).unwrap()),
        (StatusCode::OK, first.clone())
    );
    let other = json!({"operation_id": op, "credential": identity(&c), "revision": 99});
    let (status, _) = command(&c, "/api/provider-credentials/reload", other).await;
    assert_eq!(status, StatusCode::CONFLICT);
    // Nothing newer in the file: unchanged, no new version.
    let (status, text) = reload(&c, Uuid::new_v4()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["status"],
        "unchanged"
    );
    assert_eq!(rows(&c).await.len(), 1);
    // An older file never replaces what is stored.
    cli_writes(&c, &stored);
    let (status, text) = reload(&c, Uuid::new_v4()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(text.contains("source_not_newer"), "{text}");
    // Redaction: no response names a login byte.
    assert_no_login(&text, &[&stored, &rotated]);
    assert_no_login(
        &serde_json::to_string(&first).unwrap(),
        &[&stored, &rotated],
    );
    // A file that is not a login is refused without echoing it.
    cli_writes(&c, b"sk-synthetic-not-a-login");
    let (status, text) = reload(&c, Uuid::new_v4()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(text.contains("source_invalid") && !text.contains("sk-synthetic"));
}

#[tokio::test]
async fn a_provider_refusal_is_a_typed_needs_reload_state_until_reloaded() {
    let stored = codex_login("acct", NOW as i64);
    let c = codex(&stored).await;
    // Not a refresh refusal: nothing is marked.
    let (status, _) = reject(&c, "usage limit reached").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, before) = accounts(&c).await;
    assert!(before["accounts"][0].get("login_state").is_none());
    assert!(masked(&c, None, NOW as i64).await[0].provisionable);
    let (status, text) = reject(&c, "refresh token was already used").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (text, after) = accounts(&c).await;
    let account = &after["accounts"][0];
    assert_eq!(account["provisionable"], false);
    assert_eq!(account["login_state"]["reason"], "refresh_token_reused");
    assert_eq!(account["login_state"]["state"], "needs_reload");
    assert_no_login(&text, &[&stored]);
    // Selection no longer provisions it (no blind retry), and the digest says so.
    assert!(!masked(&c, None, NOW as i64).await[0].provisionable);
    let pool = c.f.db.pool().await;
    let sources = aq_playbook_domain::supervisor_digest::store::gather(
        &pool,
        NOW as i64 + 10,
        &Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(sources.credentials.len(), 1);
    assert_eq!(sources.credentials[0].reason, "refresh_token_reused");
    // The file still holds the refused login: reloading it fixes nothing.
    let (status, text) = reload(&c, Uuid::new_v4()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(text.contains("source_not_newer"), "{text}");
    // The owner logs in again: the reload clears the state.
    cli_writes(&c, &codex_login("acct", NOW as i64 + 30));
    let (status, text) = reload(&c, Uuid::new_v4()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (_, cleared) = accounts(&c).await;
    assert!(cleared["accounts"][0].get("login_state").is_none());
    assert!(masked(&c, None, NOW as i64).await[0].provisionable);
    // A refusal reported about a version that is already superseded changes nothing.
    let body = json!({"credential": identity(&c), "revision": c.f.selection.credential_revision,
        "provider_message": "invalid_grant", "version": 0});
    let (status, text) = command(&c, "/api/provider-credentials/rejected", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        accounts(&c).await.1["accounts"][0]
            .get("login_state")
            .is_none()
    );
}

/// A provider that rotates the refresh token on every refresh and refuses
/// the one it retired, as the real one does.
struct Provider {
    current: String,
}
impl Provider {
    fn accepts(&self, login: &[u8]) -> bool {
        let value: Value = serde_json::from_slice(login).unwrap();
        value["tokens"]["refresh_token"] == self.current
    }
    /// A refresh of `login`: the new login, or None when the token was retired.
    fn refresh(&mut self, login: &[u8], at_ms: i64) -> Option<Vec<u8>> {
        self.accepts(login).then(|| {
            let next = codex_login("acct", at_ms);
            self.current = format!("r{at_ms}");
            next
        })
    }
}

#[tokio::test]
async fn concurrent_cli_and_aq_rotation_never_leaves_either_stale() {
    let first = codex_login("acct", NOW as i64);
    let c = codex(&first).await;
    let id = session(&c, c.f.node.node_id, "running", true).await;
    let mut provider = Provider {
        current: format!("r{}", NOW),
    };
    // AQ's node refreshes the login it leased and writes it back: the CLI's
    // file follows, so the CLI's next refresh uses a token the provider accepts.
    let leased = lease(&c, id).await.2;
    let by_aq = provider.refresh(&leased, NOW as i64 + 10).unwrap();
    assert_eq!(session_refresh(&c, id, 0, &by_aq).await.0, StatusCode::OK);
    assert_eq!(std::fs::read(source(&c)).unwrap(), by_aq);
    let by_cli = provider
        .refresh(&std::fs::read(source(&c)).unwrap(), NOW as i64 + 20)
        .expect("the CLI's token is still the provider's current one");
    cli_writes(&c, &by_cli);
    // AQ adopts the CLI's refresh before it leases a retired token again.
    let registry = c.f.state.config.intelligence.clone().unwrap();
    let now = NOW as i64 + 30;
    let pool = c.f.db.pool().await;
    let adopted = aq_login_store::rotation::sync_sources(&pool, &registry, now);
    assert_eq!(adopted.await, 1);
    let (status, version, body) = lease(&c, id).await;
    assert_eq!((status, version.as_deref()), (StatusCode::OK, Some("2")));
    assert!(provider.accepts(&body), "AQ would lease a retired token");
    // A CLI refresh that landed first is not overwritten by AQ's write-back.
    let (mut provider, second) = (
        Provider {
            current: format!("r{}", NOW as i64 + 20),
        },
        body,
    );
    let aq_refresh = provider.refresh(&second, NOW as i64 + 40).unwrap();
    let cli_first = codex_login("acct", NOW as i64 + 50);
    cli_writes(&c, &cli_first);
    assert_eq!(
        session_refresh(&c, id, 2, &aq_refresh).await.0,
        StatusCode::OK
    );
    assert_eq!(std::fs::read(source(&c)).unwrap(), cli_first);
    // Written back to the source only while it still holds the stored login:
    // the file stays the CLI's, and a later sync stores it (it is newer).
    let pool = c.f.db.pool().await;
    let adopted = aq_login_store::rotation::sync_sources(&pool, &registry, now);
    assert_eq!(adopted.await, 1);
    assert_eq!(lease(&c, id).await.2, cli_first);
}
