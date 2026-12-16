//! Real startup packages, PostgreSQL authorization and child processes.
use super::*;
use axum::body::Body;
use http_body_util::BodyExt;
use tower::ServiceExt;
use uuid::Uuid;

const OWNER: &str = "owner@example.test";
const VIEWER: &str = "viewer@example.test";
const COMMAND: &str = "ext.test.ping";

#[derive(Clone, Default)]
struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn post(
    app: &Router,
    base: &str,
    target: (&str, &str),
    email: &str,
    csrf: bool,
    body: Value,
) -> (StatusCode, Value) {
    let mut request = Request::post(format!(
        "{base}/api/plugins/{}/commands/{}",
        target.0, target.1
    ))
    .header("x-test-verified-email", email)
    .header("content-type", "application/json");
    if csrf {
        request = request.header("x-aq-request", "1");
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}
fn body(project: Uuid, mode: &str, key: &str) -> Value {
    json!({"project_id":project,"idempotency_key":key,"input":{"mode":mode}})
}
async fn bind(pool: &sqlx::PgPool, adapter: &str) -> Uuid {
    let project = Uuid::new_v4();
    let workspace = Uuid::new_v4();
    let repository = Uuid::new_v4();
    let policy = aq_playbook_host::model::digest(&"fixture policy").unwrap();
    let policy = policy.strip_prefix("sha256:").unwrap();
    let binding = json!({"schema_version":1,"project_id":project,"name":"Dashboard plugin fixture","enabled":true,
        "repository_id":repository,"repository_binding_generation":1,"repository_adapter_reference":"aq.git.configured",
        "graph_adapter_reference":"aq.graph.configured","graph_workspace_id":workspace,"allowed_node_ids":[Uuid::new_v4()],"allowed_worker_groups":[],
        "allowed_environments":["confined-worktree"],"policy":{"identity":"fixture","revision":"1","digest":policy},
        "context":[],"ceilings":{"permissions":[],"context_bytes":8192,"wall_time_ms":60000,"memory_bytes":268435456,
        "cpu_millis":60000,"process_limit":8,"cost_limit_microunits":null,"currency":null,"require_hard_cost_enforcement":false}});
    let mut typed: aq_server::project_bindings::domain::ProjectBinding =
        serde_json::from_value(binding).unwrap();
    typed.validate(&Default::default()).unwrap();
    // Simulate an old saved binding whose adapter is no longer configured.
    typed.graph_adapter_reference = adapter.into();
    let observation = json!({"repository_id":repository,"graph_workspace_id":workspace,
        "repository_adapter_reference":"aq.git.configured","graph_adapter_reference":adapter,
        "repository":"verified","graph":"verified","repository_generation":1,"observed_at_ms":1,"expires_at_ms":30001});
    // Use the real record decoder before storing the fixture.
    let observation: aq_server::project_bindings::domain::BindingObservation =
        serde_json::from_value(observation).unwrap();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,$3)")
        .bind(project).bind(json!(typed)).bind(json!(observation)).execute(pool).await.unwrap();
    project
}
fn calls(files: &Packages, plugin: &str) -> Vec<Value> {
    fs::read_to_string(files.root().join(format!("state/{plugin}/calls")))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn authorization_precedes_allowlist_and_never_starts_refused_children() {
    for base in ["", "/aq/team"] {
        for refused in [false, true] {
            let files = Packages::new();
            files.combined();
            let (db, _state, app, _bundle) = files.app(base, refused).await;
            let pool = db.pool().await;
            let executable = files.root().join("plugins/test/bin/test");
            let original = fs::read(&executable).unwrap();
            let marker = files.root().join("child-started");
            fs::write(&executable, format!("#!/bin/sh\ntouch {:?}\n", marker)).unwrap();
            let project = bind(&pool, "aq.graph.configured").await;
            let unbound = bind(&pool, "other.graph.adapter").await;
            let cross_origin = Request::post(format!("{base}/api/plugins/test/commands/{COMMAND}"))
                .header("x-test-verified-email", OWNER)
                .header("content-type", "application/json")
                .header("x-aq-request", "1")
                .header("origin", "https://elsewhere.example.test")
                .body(Body::from(body(project, "ok", "cross-origin").to_string()))
                .unwrap();
            assert_eq!(
                app.clone().oneshot(cross_origin).await.unwrap().status(),
                StatusCode::FORBIDDEN
            );
            assert!(!marker.exists());
            for (email, csrf, id, plugin, command, expected) in [
                (
                    OWNER,
                    false,
                    project,
                    "test",
                    COMMAND,
                    StatusCode::FORBIDDEN,
                ),
                (
                    VIEWER,
                    true,
                    Uuid::nil(),
                    "missing",
                    "missing",
                    StatusCode::FORBIDDEN,
                ),
                (
                    OWNER,
                    true,
                    Uuid::nil(),
                    "missing",
                    "missing",
                    StatusCode::BAD_REQUEST,
                ),
                (
                    OWNER,
                    true,
                    Uuid::new_v4(),
                    "missing",
                    "missing",
                    StatusCode::NOT_FOUND,
                ),
                (
                    OWNER,
                    true,
                    unbound,
                    "missing",
                    "missing",
                    StatusCode::SERVICE_UNAVAILABLE,
                ),
                (
                    OWNER,
                    true,
                    project,
                    "test",
                    "ext.test.unlisted",
                    StatusCode::NOT_FOUND,
                ),
                (
                    VIEWER,
                    true,
                    project,
                    "test",
                    COMMAND,
                    StatusCode::FORBIDDEN,
                ),
                (OWNER, true, project, "ui", COMMAND, StatusCode::NOT_FOUND),
                (
                    OWNER,
                    true,
                    project,
                    "missing",
                    COMMAND,
                    StatusCode::NOT_FOUND,
                ),
            ] {
                let (status, response) = post(
                    &app,
                    base,
                    (plugin, command),
                    email,
                    csrf,
                    body(id, "ok", "refused-call"),
                )
                .await;
                assert_eq!(status, expected, "{response}");
                assert!(!marker.exists(), "refused request started a child");
            }
            if !refused {
                fs::write(&executable, original).unwrap();
            }
            let (status, response) = post(
                &app,
                base,
                ("test", COMMAND),
                OWNER,
                true,
                body(project, "ok", "valid-call"),
            )
            .await;
            assert!(!marker.exists(), "refused overlay started a child");
            assert_eq!(
                status,
                if refused {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::OK
                },
                "{response}"
            );
            assert_eq!(calls(&files, "test").len(), usize::from(!refused));
            let grants: i64 = sqlx::query_scalar("SELECT count(*) FROM playbook_grants")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(grants, 0, "Owner calls need no playbook grant");
        }
    }
}

#[tokio::test]
async fn exact_response_table_replay_keys_deadline_and_dropped_events() {
    let log = LogWriter::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    for base in ["", "/aq/team"] {
        let files = Packages::new();
        files.combined();
        // A second callable command proves the command contributes to the key.
        let dir = files.root().join("plugins/test");
        for file in ["contracts/registry.json", "contracts/notes.json"] {
            let path = dir.join(file);
            let mut registry: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let mut second = registry["commands"][COMMAND].clone();
            if file.ends_with("registry.json") {
                second["name"] = json!("ext.test.second");
            }
            registry["commands"]["ext.test.second"] = second;
            fs::write(path, serde_json::to_vec(&registry).unwrap()).unwrap();
        }
        let manifest = dir.join("plugin.toml");
        fs::write(
            &manifest,
            fs::read_to_string(&manifest)
                .unwrap()
                .replace("['ext.test.ping']", "['ext.test.ping', 'ext.test.second']"),
        )
        .unwrap();
        let (db, _state, app, _bundle) = files.app(base, false).await;
        let pool = db.pool().await;
        let first = bind(&pool, "aq.graph.configured").await;
        let second = bind(&pool, "aq.graph.configured").await;
        let mut responses = Vec::new();
        for (project, command) in [
            (first, COMMAND),
            (first, COMMAND),
            (second, COMMAND),
            (first, "ext.test.second"),
        ] {
            let response = post(
                &app,
                base,
                ("test", command),
                OWNER,
                true,
                body(project, "ok", "client-replay-key"),
            )
            .await;
            assert_eq!(response.0, StatusCode::OK);
            responses.push(response.1);
        }
        assert_eq!(responses[0], responses[1]);
        let observed = calls(&files, "test");
        assert_eq!(observed.len(), 4, "host must not cache responses");
        for (call, (project, command)) in observed.iter().zip([
            (first, COMMAND),
            (first, COMMAND),
            (second, COMMAND),
            (first, "ext.test.second"),
        ]) {
            assert_eq!(call["project_id"], json!(project));
            assert_eq!(call["command"], command);
            assert_eq!(call["input"], json!({"mode":"ok"}));
            assert_eq!(call["deadline_ms"], 1000);
            assert_eq!(
                call["idempotency_key"],
                aq_playbook_host::model::digest(&(
                    "dashboard",
                    project,
                    command,
                    "client-replay-key"
                ))
                .unwrap()
            );
            assert_ne!(call["idempotency_key"], "client-replay-key");
        }
        assert_eq!(
            observed[0]["idempotency_key"],
            observed[1]["idempotency_key"]
        );
        assert_ne!(
            observed[0]["idempotency_key"],
            observed[2]["idempotency_key"]
        );
        assert_ne!(
            observed[0]["idempotency_key"],
            observed[3]["idempotency_key"]
        );
        let ok = json!({"outcome":"ok","output":{"environment":["AQ_PLUGIN_PROTOCOL","HOME","PATH","TMPDIR"]}});
        let invalid = json!({"outcome":"refused","output":{"reason":"invalid_plugin_response"}});
        let unknown = json!({"error":"plugin_outcome_unknown"});
        for (mode, status, expected) in [
            ("ok", StatusCode::OK, ok.clone()),
            (
                "refused",
                StatusCode::OK,
                json!({"outcome":"refused","output":{"reason":"fixture_refusal"}}),
            ),
            ("invalid_shape", StatusCode::OK, invalid.clone()),
            ("wrong_outcome", StatusCode::OK, invalid.clone()),
            ("wrong_output", StatusCode::OK, invalid.clone()),
            ("oversized", StatusCode::OK, invalid),
            ("bad_json", StatusCode::SERVICE_UNAVAILABLE, unknown.clone()),
            ("nonzero", StatusCode::SERVICE_UNAVAILABLE, unknown.clone()),
            ("crash", StatusCode::SERVICE_UNAVAILABLE, unknown.clone()),
            ("timeout", StatusCode::SERVICE_UNAVAILABLE, unknown),
            ("invalid_event", StatusCode::OK, ok.clone()),
            ("host_event", StatusCode::OK, ok.clone()),
        ] {
            log.0.lock().unwrap().clear();
            let result = post(
                &app,
                base,
                ("test", COMMAND),
                OWNER,
                true,
                body(first, mode, mode),
            )
            .await;
            assert_eq!(result, (status, expected), "mode {mode}");
            // Even contract-invalid output must log its discarded events.
            let count = match mode {
                "invalid_event" | "host_event" => 2,
                "ok" | "refused" | "wrong_outcome" | "wrong_output" | "oversized" => 1,
                _ => 0,
            };
            let logs = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
            let dropped: Vec<_> = logs
                .lines()
                .filter(|line| line.contains("dashboard plugin events dropped"))
                .collect();
            assert_eq!(dropped.len(), usize::from(count > 0), "{mode}: {logs}");
            if count > 0 {
                assert!(dropped[0].contains("plugin=test"), "{logs}");
                assert!(dropped[0].contains("command=ext.test.ping"), "{logs}");
                assert!(dropped[0].contains(&format!("count={count}")), "{logs}");
            }
        }
        for mode in ["crash", "timeout"] {
            assert_eq!(
                post(
                    &app,
                    base,
                    ("test", COMMAND),
                    OWNER,
                    true,
                    body(first, mode, mode)
                )
                .await,
                (StatusCode::OK, ok.clone()),
                "retry with the same key: {mode}"
            );
        }
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM playbook_outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(events, 0);
        fs::remove_file(dir.join("bin/test")).unwrap();
        assert_eq!(
            post(
                &app,
                base,
                ("test", COMMAND),
                OWNER,
                true,
                body(first, "ok", "unavailable")
            )
            .await,
            (
                StatusCode::OK,
                json!({"outcome":"refused","output":{"reason":"plugin_unavailable"}})
            )
        );
    }
}

#[tokio::test]
async fn real_example_discovery_module_and_child_match_shared_acceptance_fixture() {
    for base in ["", "/aq/team"] {
        let files = Packages::new();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plugins/example");
        let dest = files.root().join("plugins/example");
        for file in [
            "plugin.toml",
            "bin/example",
            "contracts/registry.json",
            "contracts/notes.json",
            "dashboard/index.js",
        ] {
            fs::create_dir_all(dest.join(file).parent().unwrap()).unwrap();
            fs::copy(source.join(file), dest.join(file)).unwrap();
        }
        let (db, _state, app, _bundle) = files.app(base, false).await;
        let pool = db.pool().await;
        let project = bind(&pool, "aq.graph.configured").await;
        let (status, _, listing) = request(
            &app,
            Request::get(format!("{base}/api/plugins")),
            Some(OWNER),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let listing: Value = serde_json::from_slice(&listing).unwrap();
        assert_eq!(
            listing["plugins"][0],
            json!({"name":"example","version":"1.0.0","host_api":1,
            "entry":format!("{base}/plugin-assets/example/index.js"),"commands":["ext.example.lookup"]})
        );
        let (status, _, module) = request(
            &app,
            Request::get(listing["plugins"][0]["entry"].as_str().unwrap()),
            Some(OWNER),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(module, fs::read(source.join("dashboard/index.js")).unwrap());
        let input = json!({"project_id":project,"idempotency_key":"example-lookup-1","input":{"reference":"AQ-23"}});
        let expected = (
            StatusCode::OK,
            json!({"outcome":"ok","output":{"title":"Fixture AQ-23"}}),
        );
        for _ in 0..2 {
            assert_eq!(
                post(
                    &app,
                    base,
                    ("example", "ext.example.lookup"),
                    OWNER,
                    true,
                    input.clone()
                )
                .await,
                expected
            );
        }
        let observed = calls(&files, "example");
        assert_eq!(observed.len(), 2, "replay still invokes the real child");
        let key = aq_playbook_host::model::digest(&(
            "dashboard",
            project,
            "ext.example.lookup",
            "example-lookup-1",
        ))
        .unwrap();
        for call in observed {
            assert_eq!(call["protocol"], "aq.plugin/1");
            assert_eq!(call["command"], "ext.example.lookup");
            assert_eq!(call["project_id"], json!(project));
            assert_eq!(call["input"], json!({"reference":"AQ-23"}));
            assert_eq!(call["deadline_ms"], 1000);
            assert_eq!(call["idempotency_key"], key);
            assert_ne!(call["idempotency_key"], "example-lookup-1");
        }
        assert_eq!(
            request(
                &app,
                Request::get(format!("{base}/plugins/example/lookup/AQ-23")),
                Some(OWNER)
            )
            .await
            .0,
            StatusCode::OK
        );
    }
}
