//! `provider.credential.reload`: a login the owner's CLI rotated reaches the
//! stored lineage without a server restart, a provider refusal is a typed
//! `needs_reload` state, and AQ's and the CLI's rotations no longer strand
//! each other. Login bytes are synthetic and must never appear in a response.
use super::*;

fn codex_login(account: &str, at: i64) -> Vec<u8> {
    let mut value: Value = serde_json::from_slice(&super::codex_login(account, at)).unwrap();
    value["tokens"]["access_token"] = json!(format!("synthetic-access-{at}"));
    value["tokens"]["id_token"] = json!(format!("synthetic-id-{at}"));
    serde_json::to_vec(&value).unwrap()
}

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
    let provider = Probe::new(StatusCode::OK, "{}").await;
    aq_login_store::rotation::probe::with_endpoint(
        provider.endpoint.clone(),
        command_at(c, path, body),
    )
    .await
}
async fn command_at(c: &Case, path: &str, body: Value) -> (StatusCode, String) {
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

struct Probe {
    endpoint: String,
    hits: Arc<std::sync::atomic::AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}
impl Probe {
    async fn new(status: StatusCode, body: &str) -> Self {
        let body = body.to_owned();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let app = Router::new().route(
            "/usage",
            axum::routing::get(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = body.clone();
                async move { (status, body) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/usage", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            endpoint,
            hits,
            task,
        }
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn reload(c: &Case, operation: Uuid) -> (StatusCode, String) {
    let body = json!({"operation_id": operation, "credential": identity(c),
        "revision": c.f.selection.credential_revision});
    command(
        c,
        "/api/v1/commands/provider.credential.reload",
        json!({"params":body}),
    )
    .await
}
async fn reject(c: &Case, message: &str) -> (StatusCode, String) {
    let body = json!({"credential": identity(c), "revision": c.f.selection.credential_revision,
        "provider_message": message});
    command(
        c,
        "/api/v1/commands/provider.credential.report_rejection",
        json!({"params":body}),
    )
    .await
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
        let login: Value = serde_json::from_slice(login).unwrap();
        for key in ["refresh_token", "access_token", "id_token"] {
            let token = login["tokens"][key].as_str().unwrap();
            assert!(!text.contains(token), "{key} leaked");
        }
    }
    for word in [
        "\"refresh_token\"",
        "\"access_token\"",
        "\"id_token\"",
        "auth.json",
    ] {
        assert!(!text.contains(word), "{word} leaked: {text}");
    }
}

#[derive(Clone, Default)]
struct Logs(Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn probe_refusal_is_typed_and_redacted_in_responses_logs_actions_and_digest() {
    let stored = codex_login("acct", NOW as i64);
    let c = codex(&stored).await;
    let rotated = codex_login("acct", NOW as i64 + 5);
    let second = codex_login("acct", NOW as i64 + 10);
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    let _trace = tracing::subscriber::set_default(subscriber);
    for (reason, candidate) in [
        ("refresh_token_reused", &rotated),
        ("invalid_grant", &second),
    ] {
        cli_writes(&c, candidate);
        let private = format!("{reason}: {}", String::from_utf8_lossy(candidate));
        let probe = Probe::new(StatusCode::BAD_REQUEST, &private).await;
        let body = json!({"params":{"operation_id":Uuid::new_v4(),"credential":identity(&c),
            "revision":c.f.selection.credential_revision}});
        let (status, response) = aq_login_store::rotation::probe::with_endpoint(
            probe.endpoint.clone(),
            command_at(
                &c,
                "/api/v1/commands/provider.credential.reload",
                body.clone(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{response}");
        assert!(response.contains("needs_reload"));
        assert_no_login(&response, &[&stored, &rotated, &second]);
        let replay = aq_login_store::rotation::probe::with_endpoint(
            probe.endpoint.clone(),
            command_at(&c, "/api/v1/commands/provider.credential.reload", body),
        )
        .await;
        assert_eq!(replay, (status, response));
        let body = json!({"params":{"operation_id":Uuid::new_v4(),"credential":identity(&c),
            "revision":c.f.selection.credential_revision}});
        let refused = aq_login_store::rotation::probe::with_endpoint(
            probe.endpoint.clone(),
            command_at(&c, "/api/v1/commands/provider.credential.reload", body),
        )
        .await;
        assert!(refused.1.contains("source_not_newer"));
        assert_eq!(
            probe.hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "do not retry a refused token"
        );
        assert!(
            rows(&c).await.is_empty(),
            "a refused login must not be adopted"
        );
        let (text, page) = accounts(&c).await;
        assert_eq!(page["accounts"][0]["login_state"]["reason"], reason);
        assert_no_login(&text, &[&stored, &rotated]);
        // Reports may contain provider text too; classify, never retain it.
        let (status, response) = reject(&c, &private).await;
        assert_eq!(status, StatusCode::OK);
        assert_no_login(&response, &[&stored, &rotated]);
    }
    let pool = c.f.db.pool().await;
    for table in [
        "command_audit",
        "dashboard_operations",
        "credential_reload_operations",
        "credential_login_states",
    ] {
        let records: String = sqlx::query_scalar(&format!(
            "SELECT coalesce(jsonb_agg(to_jsonb(t)), '[]'::jsonb)::text FROM {table} t"
        ))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_no_login(&records, &[&stored, &rotated, &second]);
    }
    assert!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM command_audit")
            .fetch_one(&pool)
            .await
            .unwrap()
            >= 4
    );
    let sources = aq_playbook_domain::supervisor_digest::store::gather(
        &pool,
        NOW as i64 + 10,
        &Default::default(),
        aq_playbook_domain::supervisor_digest::WorkerScope {
            #[cfg(feature = "project_environments")]
            boot: None,
            projects: &Default::default(),
            offline_after_secs: 60,
        },
    )
    .await
    .unwrap();
    use aq_playbook_domain::supervisor_digest::{self, Scope};
    let findings = supervisor_digest::compose(
        Scope::Global,
        NOW as i64 + 10,
        &supervisor_digest::Settings {
            limits: Default::default(),
            longest_merge_queue_wait_ms: 3_600_000,
        },
        &sources,
    );
    let rendered = supervisor_digest::render(Scope::Global, NOW as i64 + 10, &findings);
    assert!(rendered.contains("invalid_grant"));
    assert_no_login(&rendered, &[&stored, &rotated, &second]);
    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(!logs.is_empty(), "capture must exercise logging");
    assert_no_login(&logs, &[&stored, &rotated, &second]);
}

#[tokio::test]
async fn concurrent_operation_replays_and_receipt_failure_rolls_back_swap() {
    let stored = codex_login("acct", NOW as i64);
    let c = codex(&stored).await;
    cli_writes(&c, &codex_login("acct", NOW as i64 + 10));
    let pool = c.f.db.pool().await;
    sqlx::raw_sql("CREATE FUNCTION reject_reload_receipt() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'receipt fault'; END $$; CREATE TRIGGER reject_reload_receipt BEFORE INSERT ON credential_reload_operations FOR EACH ROW EXECUTE FUNCTION reject_reload_receipt();")
        .execute(&pool).await.unwrap();
    let op = Uuid::new_v4();
    assert_eq!(reload(&c, op).await.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(rows(&c).await.is_empty());
    sqlx::query("DROP TRIGGER reject_reload_receipt ON credential_reload_operations")
        .execute(&pool)
        .await
        .unwrap();
    let (first, second) = tokio::join!(reload(&c, op), reload(&c, op));
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(first, second);
    assert_eq!(rows(&c).await.len(), 1);
    let probe = Probe::new(StatusCode::INTERNAL_SERVER_ERROR, "unavailable").await;
    let replay = aq_login_store::rotation::probe::with_endpoint(
        probe.endpoint.clone(),
        command_at(
            &c,
            "/api/provider-credentials/reload",
            json!({"operation_id":op,"credential":identity(&c),
            "revision":c.f.selection.credential_revision}),
        ),
    )
    .await;
    assert_eq!(
        first, replay,
        "replay must not contact the unavailable provider"
    );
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
    cli_writes(&c, b"synthetic-not-a-login");
    let (status, text) = reload(&c, Uuid::new_v4()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(text.contains("source_invalid") && !text.contains("synthetic-not-a-login"));
}

#[tokio::test]
async fn a_provider_refusal_is_a_typed_needs_reload_state_until_reloaded() {
    let stored = codex_login("acct", NOW as i64);
    let c = codex(&stored).await;
    let id = session(&c, c.f.node.node_id, "running", true).await;
    // Not a refresh refusal: nothing is marked.
    let (status, _) = reject(&c, "usage limit reached").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, before) = accounts(&c).await;
    assert!(before["accounts"][0].get("login_state").is_none());
    assert_eq!(before["contract"], "human-provider-accounts-3");
    let profile = &before["accounts"][0]["profiles"][0];
    assert_eq!(profile["sign_in"]["state"], "unknown");
    assert_eq!(profile["sign_in"]["reason"], "not_validated");
    assert_eq!(profile["credential"], identity(&c));
    assert_eq!(profile["revision"], c.f.selection.credential_revision);
    assert_eq!(profile["needs_reload"], false);
    assert!(profile.get("rejection").is_none());
    assert!(masked(&c, None, NOW as i64).await[0].provisionable);
    let (status, text) = reject(&c, "refresh token was already used").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (text, after) = accounts(&c).await;
    let account = &after["accounts"][0];
    assert_eq!(account["provisionable"], false);
    assert_eq!(account["login_state"]["reason"], "refresh_token_reused");
    assert_eq!(account["login_state"]["state"], "needs_reload");
    let profile = &account["profiles"][0];
    assert_eq!(profile["credential"], identity(&c));
    assert_eq!(profile["needs_reload"], true);
    assert_eq!(profile["provisionable"], false);
    assert_eq!(profile["rejection"]["reason"], "refresh_token_reused");
    assert!(profile["rejection"]["since_ms"].as_u64().unwrap() > 0);
    assert_eq!(profile["sign_in"]["state"], "needs_reload");
    assert_eq!(profile["sign_in"]["reason"], "refresh_token_reused");
    assert_eq!(account["sign_in"], profile["sign_in"]);
    let refused = lease(&c, id).await;
    assert_eq!(refused.0, StatusCode::CONFLICT);
    assert!(String::from_utf8_lossy(&refused.2).contains("needs_reload"));
    assert_no_login(&text, &[&stored]);
    // Selection no longer provisions it (no blind retry), and the digest says so.
    assert!(!masked(&c, None, NOW as i64).await[0].provisionable);
    let pool = c.f.db.pool().await;
    let sources = aq_playbook_domain::supervisor_digest::store::gather(
        &pool,
        NOW as i64 + 10,
        &Default::default(),
        aq_playbook_domain::supervisor_digest::WorkerScope {
            #[cfg(feature = "project_environments")]
            boot: None,
            projects: &Default::default(),
            offline_after_secs: 60,
        },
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
    let profile = &cleared["accounts"][0]["profiles"][0];
    assert_eq!(profile["needs_reload"], false);
    assert!(profile.get("rejection").is_none());
    // The reload's live probe is current sign-in evidence.
    assert_eq!(profile["sign_in"]["state"], "verified");
    let at = profile["sign_in"]["evidence_at_ms"].as_i64().unwrap();
    assert_eq!(profile["sign_in"]["fresh_until_ms"], at + 1_800_000);
    assert_eq!(cleared["sign_in_fresh_for_ms"], 1_800_000);
    assert!(masked(&c, None, NOW as i64).await[0].provisionable);
    assert_eq!(lease(&c, id).await.0, StatusCode::OK);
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

#[tokio::test]
async fn global_supervisor_can_reload_through_the_command_surface() {
    assert!(!aq_supervisor_control::owner::names_only(
        Uuid::new_v4(),
        &axum::http::Method::POST,
        "/api/provider-credentials/reload",
        None
    ));
    let stored = codex_login("acct", NOW as i64);
    let c = codex(&stored).await;
    let (_, token) = super::supervisor_login::supervisor(&c).await;
    let rotated = codex_login("acct", NOW as i64 + 10);
    cli_writes(&c, &rotated);
    let provider = Probe::new(StatusCode::OK, "{}").await;
    let response = aq_login_store::rotation::probe::with_endpoint(
        provider.endpoint.clone(),
        post(
            aq_server::build_worker_router_with_owner_app(
                c.f.state.clone(),
                aq_server::build_admin_router(c.f.state.clone()),
            ),
            "/api/v1/commands/provider.credential.reload",
            json!({"params":{"operation_id":Uuid::new_v4(),"credential":identity(&c),
            "revision":c.f.selection.credential_revision}}),
            Some(&token),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["status"], "reloaded");
    assert_no_login(&String::from_utf8_lossy(&body), &[&stored, &rotated]);
}

#[tokio::test]
async fn claude_reload_probes_and_stores_only_the_normalized_token() {
    let c = setup_as(
        CredentialKind::SubscriptionLogin,
        Some("anthropic"),
        b"synthetic-claude-old",
    )
    .await;
    cli_writes(&c, b"synthetic-claude-new\r\n");
    let (status, response) = reload(&c, Uuid::new_v4()).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert!(!response.contains("synthetic-claude"));
    let registry = c.f.state.config.intelligence.clone().unwrap();
    let profile = &c.f.selection.choice.credential_profile;
    let head = aq_login_store::sources::newest_source(
        &c.f.db.pool().await,
        &registry,
        profile,
        c.f.selection.credential_revision,
    )
    .await
    .unwrap()
    .unwrap();
    let stored = aq_login_store::source_or_configured(&registry, 0, Some(&head)).unwrap();
    assert_eq!(stored.bytes(), b"synthetic-claude-new");
}

#[tokio::test]
async fn unsuccessful_probe_keeps_the_stored_login_and_a_changed_source_is_reread() {
    let stored = codex_login("acct", NOW as i64);
    let c = codex(&stored).await;
    cli_writes(&c, &codex_login("acct", NOW as i64 + 5));
    let probe = Probe::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "synthetic-private-response",
    )
    .await;
    let body = json!({"operation_id":Uuid::new_v4(), "credential":identity(&c),
        "revision":c.f.selection.credential_revision});
    let result = aq_login_store::rotation::probe::with_endpoint(
        probe.endpoint.clone(),
        command_at(&c, "/api/provider-credentials/reload", body),
    )
    .await;
    assert_eq!(result.0, StatusCode::CONFLICT);
    assert!(result.1.contains("probe_failed") && !result.1.contains("synthetic-private-response"));
    assert!(rows(&c).await.is_empty());
    let next = codex_login("acct", NOW as i64 + 10);
    let path = source(&c);
    let replacement = next.clone();
    let app = Router::new().route(
        "/usage",
        axum::routing::get(move || {
            std::fs::write(&path, &replacement).unwrap();
            async { StatusCode::OK }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/usage", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let body = json!({"operation_id":Uuid::new_v4(), "credential":identity(&c),
        "revision":c.f.selection.credential_revision});
    let result = aq_login_store::rotation::probe::with_endpoint(
        endpoint,
        command_at(&c, "/api/provider-credentials/reload", body),
    )
    .await;
    task.abort();
    assert_eq!(result.0, StatusCode::CONFLICT);
    assert!(result.1.contains("source_not_newer"));
    assert!(rows(&c).await.is_empty());
    assert_eq!(reload(&c, Uuid::new_v4()).await.0, StatusCode::OK);
    let id = session(&c, c.f.node.node_id, "running", true).await;
    assert_eq!(lease(&c, id).await.2, next);
}

/// An HTTP OAuth endpoint that retires each refresh token after one use.
struct Provider {
    origin: String,
    login: Arc<std::sync::Mutex<Vec<u8>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Provider {
    async fn new(first: &[u8]) -> Self {
        use axum::{
            Json,
            extract::{Form, State},
            routing::{get, post},
        };
        type Login = Arc<std::sync::Mutex<Vec<u8>>>;
        async fn token(
            State(login): State<Login>,
            Form(form): Form<std::collections::HashMap<String, String>>,
        ) -> (StatusCode, Json<Value>) {
            let mut login = login.lock().unwrap();
            let current: Value = serde_json::from_slice(&login).unwrap();
            if form.get("grant_type").map(String::as_str) != Some("refresh_token")
                || form.get("refresh_token").map(String::as_str)
                    != current["tokens"]["refresh_token"].as_str()
            {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":"invalid_grant", "code":"refresh_token_reused"})),
                );
            }
            let at = current["last_refresh"]
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
                .timestamp_millis()
                + 10;
            *login = codex_login("acct", at);
            (
                StatusCode::OK,
                Json(serde_json::from_slice(&login).unwrap()),
            )
        }
        async fn usage(State(login): State<Login>, headers: axum::http::HeaderMap) -> StatusCode {
            let value: Value = serde_json::from_slice(&login.lock().unwrap()).unwrap();
            let expected = format!(
                "Bearer {}",
                value["tokens"]["access_token"].as_str().unwrap()
            );
            if headers.get("authorization").and_then(|h| h.to_str().ok()) == Some(expected.as_str())
            {
                StatusCode::OK
            } else {
                StatusCode::UNAUTHORIZED
            }
        }
        let login = Arc::new(std::sync::Mutex::new(first.to_vec()));
        let app = Router::new()
            .route("/token", post(token))
            .route("/usage", get(usage))
            .with_state(login.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            origin,
            login,
            task,
        }
    }
    fn accepts(&self, login: &[u8]) -> bool {
        *self.login.lock().unwrap() == login
    }
    async fn refresh(&self, login: &[u8]) -> Option<Vec<u8>> {
        let value: Value = serde_json::from_slice(login).unwrap();
        let response = reqwest::Client::new()
            .post(format!("{}/token", self.origin))
            .form(&[
                ("grant_type", "refresh_token"),
                (
                    "refresh_token",
                    value["tokens"]["refresh_token"].as_str().unwrap(),
                ),
            ])
            .send()
            .await
            .unwrap();
        if response.status().is_success() {
            Some(response.bytes().await.unwrap().to_vec())
        } else {
            None
        }
    }
    async fn sync(&self, c: &Case) -> usize {
        let registry = c.f.state.config.intelligence.clone().unwrap();
        let pool = c.f.db.pool().await;
        aq_login_store::rotation::probe::with_endpoint(
            format!("{}/usage", self.origin),
            aq_login_store::rotation::sync_sources(&pool, &registry, NOW as i64 + 100),
        )
        .await
    }
}
impl Drop for Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn concurrent_cli_and_aq_rotation_recovers_with_a_mocked_token_endpoint() {
    let first = codex_login("acct", NOW as i64);
    let c = codex(&first).await;
    let id = session(&c, c.f.node.node_id, "running", true).await;
    let provider = Provider::new(&first).await;
    // AQ publishes its successful rotation, so the CLI can refresh it next.
    let by_aq = provider.refresh(&lease(&c, id).await.2).await.unwrap();
    assert_eq!(session_refresh(&c, id, 0, &by_aq).await.0, StatusCode::OK);
    assert_eq!(std::fs::read(source(&c)).unwrap(), by_aq);
    let by_cli = provider
        .refresh(&std::fs::read(source(&c)).unwrap())
        .await
        .unwrap();
    cli_writes(&c, &by_cli);
    assert_eq!(provider.sync(&c).await, 1);
    let (status, version, body) = lease(&c, id).await;
    assert_eq!((status, version.as_deref()), (StatusCode::OK, Some("2")));
    assert!(provider.accepts(&body));
    // Both refresh the same token concurrently: exactly one can win.
    let (aq, cli) = tokio::join!(provider.refresh(&body), provider.refresh(&body));
    assert_ne!(aq.is_some(), cli.is_some());
    let winner = if let Some(aq) = aq {
        assert_eq!(session_refresh(&c, id, 2, &aq).await.0, StatusCode::OK);
        aq
    } else {
        let cli = cli.unwrap();
        cli_writes(&c, &cli);
        assert_eq!(reject(&c, "refresh_token_reused").await.0, StatusCode::OK);
        let body = json!({"operation_id":Uuid::new_v4(), "credential":identity(&c),
            "revision":c.f.selection.credential_revision});
        let result = aq_login_store::rotation::probe::with_endpoint(
            format!("{}/usage", provider.origin),
            command_at(&c, "/api/provider-credentials/reload", body),
        )
        .await;
        assert_eq!(result.0, StatusCode::OK, "{}", result.1);
        cli
    };
    assert_eq!(lease(&c, id).await.2, winner);
    assert_eq!(std::fs::read(source(&c)).unwrap(), winner);
    assert!(provider.accepts(&winner));
    // A newer CLI file arriving before AQ persists its refresh is preserved.
    let aq_refresh = provider.refresh(&winner).await.unwrap();
    let cli_first = provider.refresh(&aq_refresh).await.unwrap();
    cli_writes(&c, &cli_first);
    assert_eq!(
        session_refresh(&c, id, 3, &aq_refresh).await.0,
        StatusCode::OK
    );
    assert_eq!(std::fs::read(source(&c)).unwrap(), cli_first);
    assert_eq!(provider.sync(&c).await, 1);
    assert_eq!(lease(&c, id).await.2, cli_first);
    assert!(provider.accepts(&cli_first));
}
