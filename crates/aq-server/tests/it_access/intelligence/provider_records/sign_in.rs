//! Sign-in state of provider records (`aq_login_store::sign_in`): a login
//! imported without a source file and one read from a source file are both
//! probed live, can be refused (`needs_reload`), and read `unknown` with a
//! reason otherwise; evidence carries its time and freshness bound. Login
//! bytes are synthetic and never appear in an answer, a log or a table.
use super::*;
use aq_login_store::sign_in::FRESH_FOR_MS;

const NOW: i64 = 1_000_000;

/// A provider usage endpoint answering `status` and `body`, counting calls
/// and keeping the bearer tokens it was sent.
struct Probe {
    endpoint: String,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Probe {
    async fn new(status: StatusCode, body: &str) -> Self {
        let body = body.to_owned();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let app = Router::new().route(
            "/usage",
            axum::routing::get(move |headers: axum::http::HeaderMap| {
                let bearer = headers
                    .get("authorization")
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                log.lock().unwrap().push(bearer);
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
            seen,
            task,
        }
    }
    fn calls(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
    async fn run<F: std::future::Future>(&self, future: F) -> F::Output {
        aq_login_store::rotation::probe::with_endpoint(self.endpoint.clone(), future).await
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        self.task.abort();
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

fn token(label: &str) -> String {
    format!(
        "{}-{label}-{}",
        ["sk", "ant", "oat01"].join("-"),
        Uuid::new_v4().simple()
    )
}

fn sign_ins(listed: &Value) -> std::collections::BTreeMap<String, Value> {
    (listed["records"].as_array().unwrap().iter())
        .map(|r| {
            (
                r["record_id"].as_str().unwrap().to_owned(),
                r["sign_in"].clone(),
            )
        })
        .collect()
}

fn unknown(reason: &str) -> Value {
    json!({"state": "unknown", "reason": reason, "evidence_at_ms": null, "fresh_until_ms": null})
}
fn verified(at: i64) -> Value {
    json!({"state": "verified", "reason": null, "evidence_at_ms": at,
        "fresh_until_ms": at + FRESH_FOR_MS})
}

#[tokio::test]
async fn imported_and_file_logins_report_verified_refused_or_unknown_sign_in() {
    let (db, state, _) = setup(registry(None)).await;
    let dir = tempfile::tempdir().unwrap();
    let mut reg = state.config.intelligence.as_ref().unwrap().config.clone();
    reg.material_store = Some(dir.path().join("material"));
    let state = configured(&state, &reg);
    let app = aq_server::build_admin_router(state.clone());
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    let _trace = tracing::subscriber::set_default(subscriber);
    let mut secrets = Vec::new();
    let mut answers = Vec::new();

    // A login file on the server host (owner-only), and an upload-only record.
    let file_login = token("file");
    let source = dir.path().join("claude-token");
    std::fs::write(&source, format!("{file_login}\n")).unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
    secrets.extend([file_login.clone(), source.display().to_string()]);
    let mut with_file = spec("anthropic", "claude_oauth_token");
    with_file.account_reference = "anthropic-file".into();
    with_file.source_file = Some(source.clone());
    let mut ids = Vec::new();
    for s in [spec("anthropic", "claude_oauth_token"), with_file] {
        let (status, added) = call(
            &app,
            "/api/provider-records",
            Some(add_body(&s)),
            Session::Owner,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{added}");
        ids.push(added["record_id"].as_str().unwrap().to_owned());
    }
    let (imported, file) = (ids[0].clone(), ids[1].clone());
    let (status, listed) = call(&app, "/api/provider-records", None, Session::Owner).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["server_time_ms"], NOW);
    assert_eq!(listed["sign_in_fresh_for_ms"], FRESH_FOR_MS);
    assert_eq!(listed["sign_in_contract"], "provider-sign-in-1");
    let states = sign_ins(&listed);
    assert_eq!(states[&imported], unknown("no_login"));
    assert_eq!(states[&file], unknown("not_validated"));
    answers.push(listed);

    // An import is probed live with the imported login and answers verified.
    let path = "/api/v1/commands/provider.login.import";
    let import = |login: &str| {
        let body = json!({"operation_id": Uuid::new_v4(), "provider": "anthropic",
            "record_id": imported, "login": login});
        json!({"operation_id": body["operation_id"], "params": body})
    };
    let first_login = token("import");
    secrets.push(first_login.clone());
    let accepting = Probe::new(StatusCode::OK, "{}").await;
    let body = import(&first_login);
    let (status, first) = accepting
        .run(call(&app, path, Some(body.clone()), Session::Owner))
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["version"], 1);
    assert_eq!(first["sign_in"], verified(NOW));
    assert_eq!(accepting.calls(), [format!("Bearer {first_login}")]);
    let (_, replay) = accepting
        .run(call(&app, path, Some(body), Session::Owner))
        .await;
    assert_eq!(replay, first);
    assert_eq!(accepting.calls().len(), 1, "a replay does not probe again");
    answers.extend([first, replay]);

    // The server's pass probes the file login; the fresh import is not due.
    let loaded = state.intelligence().unwrap();
    let pool = db.pool().await;
    let probed = accepting
        .run(aq_login_store::sign_in::validate_due(&pool, &loaded, NOW))
        .await;
    assert_eq!(probed, 1);
    assert_eq!(accepting.calls()[1], format!("Bearer {file_login}"));
    let (_, listed) = call(&app, "/api/provider-records", None, Session::Owner).await;
    let states = sign_ins(&listed);
    assert_eq!(states[&imported], verified(NOW));
    assert_eq!(states[&file], verified(NOW));
    let (status, shown) = call(
        &app,
        &format!("/api/provider-records/{imported}"),
        None,
        Session::Owner,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["sign_in"], verified(NOW));
    assert_eq!(shown["server_time_ms"], NOW);
    let profile = &shown["credential_profile"];
    let credential = format!(
        "{}@{}",
        profile["id"].as_str().unwrap(),
        profile["version"].as_str().unwrap()
    );
    answers.extend([listed, shown]);

    // A refusal reported for the imported login marks it needs_reload.
    let report = json!({"params": {"credential": credential, "revision": 1,
        "provider_message": format!("invalid_grant for {first_login}")}});
    let (status, marked) = call(
        &app,
        "/api/v1/commands/provider.credential.report_rejection",
        Some(report),
        Session::Owner,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{marked}");
    assert_eq!(marked["state"], "needs_reload");
    let refused = json!({"state": "needs_reload", "reason": "invalid_grant",
        "evidence_at_ms": NOW, "fresh_until_ms": null});
    let (_, listed) = call(&app, "/api/provider-records", None, Session::Owner).await;
    assert_eq!(sign_ins(&listed)[&imported], refused);
    assert_eq!(sign_ins(&listed)[&file], verified(NOW));
    let (status, accounts) = call(&app, "/api/human/provider-accounts", None, Session::Owner).await;
    assert_eq!(status, StatusCode::OK, "{accounts}");
    assert_eq!(accounts["contract"], "human-provider-accounts-3");
    assert_eq!(accounts["sign_in_fresh_for_ms"], FRESH_FOR_MS);
    let account = |name: &str| {
        (accounts["accounts"].as_array().unwrap().iter())
            .find(|a| a["account_reference"] == name)
            .unwrap()
            .clone()
    };
    let owner = account("anthropic-owner");
    assert_eq!(owner["login_state"]["state"], "needs_reload");
    assert_eq!(owner["sign_in"], refused);
    assert_eq!(owner["profiles"][0]["credential"], credential);
    assert_eq!(owner["profiles"][0]["sign_in"], refused);
    assert_eq!(account("anthropic-file")["sign_in"], verified(NOW));
    let mut selected = loaded.credentials.clone();
    aq_login_store::mask_stale(
        &mut pool.acquire().await.unwrap(),
        &loaded,
        &mut selected,
        aq_login_store::LoginSelection::At(NOW),
    )
    .await
    .unwrap();
    let provisionable = |reference: &str| {
        (selected.iter())
            .find(|c| c.account_reference == reference)
            .unwrap()
            .provisionable
    };
    assert!(
        !provisionable("anthropic-owner"),
        "a refused import is not selected"
    );
    assert!(provisionable("anthropic-file"));
    answers.extend([marked, listed, accounts.clone()]);

    // A newer import clears the mark; the provider's refusal of it marks it again.
    let second_login = token("refused");
    secrets.push(second_login.clone());
    let refusing = Probe::new(
        StatusCode::UNAUTHORIZED,
        &format!("{{\"error\":\"invalid_grant\",\"token\":\"{second_login}\"}}"),
    )
    .await;
    let (status, second) = refusing
        .run(call(
            &app,
            path,
            Some(import(&second_login)),
            Session::Owner,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["version"], 2);
    assert_eq!(second["sign_in"], refused);
    // No answer from the provider: unknown, not the older login's evidence.
    let third_login = token("unanswered");
    secrets.push(third_login.clone());
    let failing = Probe::new(StatusCode::SERVICE_UNAVAILABLE, &third_login).await;
    let (status, third) = failing
        .run(call(&app, path, Some(import(&third_login)), Session::Owner))
        .await;
    assert_eq!(status, StatusCode::OK, "{third}");
    assert_eq!(third["sign_in"], unknown("not_validated"));
    assert_eq!(failing.calls(), [format!("Bearer {third_login}")]);
    answers.extend([second, third]);

    // Evidence older than the bound reads as unknown, with its time.
    let later = NOW + FRESH_FOR_MS;
    let stale = AppState {
        clock: Arc::new(move || Utc.timestamp_millis_opt(later).unwrap()),
        ..state.clone()
    };
    let stale_app = aq_server::build_admin_router(stale);
    let (_, listed) = call(&stale_app, "/api/provider-records", None, Session::Owner).await;
    assert_eq!(listed["server_time_ms"], later);
    assert_eq!(
        sign_ins(&listed)[&file],
        json!({"state": "unknown", "reason": "evidence_stale", "evidence_at_ms": NOW,
            "fresh_until_ms": later})
    );
    answers.push(listed);

    // No login material in any answer, log line or table.
    let mut tables = Vec::new();
    for table in [
        "provider_record_operations",
        "credential_login_states",
        "credential_login_validations",
        "command_audit",
    ] {
        let rows: String = sqlx::query_scalar(&format!(
            "SELECT coalesce(jsonb_agg(to_jsonb(t)), '[]'::jsonb)::text FROM {table} t"
        ))
        .fetch_one(&pool)
        .await
        .unwrap();
        tables.push(rows);
    }
    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(!logs.is_empty(), "capture must exercise logging");
    let fingerprints: Vec<String> = loaded.fingerprints.iter().flatten().cloned().collect();
    for text in answers
        .iter()
        .map(Value::to_string)
        .chain(tables)
        .chain([logs])
    {
        for secret in &secrets {
            assert!(!text.contains(secret.as_str()), "login material leaked");
        }
        assert!(!text.contains("sk-ant"), "login material leaked");
    }
    for answer in &answers {
        let text = answer.to_string();
        for fingerprint in &fingerprints {
            assert!(!text.contains(fingerprint.as_str()), "fingerprint leaked");
        }
    }
}
