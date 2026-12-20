//! Actual configured startup metadata; deliberately not an engine catalog cache.
use super::*;
use crate::playbook_fixtures::dev_get;
use axum::{Router, body::Body, http::Request};
use http_body_util::BodyExt;
use tower::ServiceExt;

#[path = "../../../examples/support/development_definition.rs"]
mod development_definition;

async fn read(app: &Router, email: &str, query: &str) -> (u16, Value) {
    get(
        app,
        email,
        &format!("/api/playbooks/inspection/loaded-definitions{query}"),
    )
    .await
}

async fn get(app: &Router, email: &str, path: &str) -> (u16, Value) {
    let response = dev_get(app, email, path).await;
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn capability(app: &Router, email: &str) -> bool {
    let response = dev_get(app, email, "/api/v1/bootstrap").await;
    assert_eq!(response.status(), 200);
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    body["data"]["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|cap| cap["name"] == "playbooks.loaded-definitions.read")
        .unwrap()["enabled"]
        == true
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_startup_definitions_are_redacted_historical_and_do_not_read_engine_snapshot() {
    let mut s = setup().await;
    let original: Artifact =
        serde_json::from_slice(&std::fs::read(&s.artifact_path).unwrap()).unwrap();
    let mut content = original.content;
    content.playbook.purpose = "é".repeat(3000);
    let original = Artifact::seal(content).unwrap();
    private(&s.artifact_path, serde_json::to_vec(&original).unwrap());
    s.f.state.config = Arc::new(toml::from_str::<Config>(&s.text).unwrap());
    let runtime = aq_server::playbooks::runtime::Runtime::start(
        &s.f.state,
        s.f.state.config.playbooks.clone().unwrap(),
    )
    .await
    .unwrap();
    assert!(runtime.driver.loaded_definitions_available());
    let app = aq_server::build_admin_router_with_playbooks(
        s.f.state.clone(),
        Some(runtime.driver.clone()),
    );
    assert!(capability(&app, "owner@localhost").await);
    let (status, page) = read(&app, "owner@localhost", "").await;
    assert_eq!(status, 200, "{page}");
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../../protocol/playbooks-loaded-definitions/v1/schema.json"
    ))
    .unwrap();
    assert!(
        aq_agent_api::check(&schema, &schema, &page),
        "public loaded definition DTO schema mismatch"
    );
    assert_eq!(page["api_version"], "playbooks-loaded-definitions-1");
    assert_eq!(page["namespace"]["id"], json!(s.namespace));
    assert_eq!(page["source"], "runtime_startup_configuration");
    assert_eq!(page["current_catalog"], false);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    let item = &page["items"][0];
    assert_eq!(item["artifact"], original.digest);
    assert_eq!(
        item["executable_fingerprint"],
        original.executable_fingerprint
    );
    assert_eq!(item["source_digest"], original.content.source.digest);
    assert_eq!(item["name"], original.content.playbook.id);
    assert_eq!(item["entries"], json!(["main"]));
    assert_eq!(item["dependency_pins"], json!({}));
    assert_eq!(item["purpose_truncated"], true);
    assert_eq!(item["purpose"].as_str().unwrap().len(), 4096);
    assert_eq!(item["purpose"], "é".repeat(2048));
    for private in [
        "synthetic optional-owner mailbox delivery",
        "source_map",
        "registry",
        "artifact_file",
        "password=test",
        "required_capabilities",
    ] {
        assert!(!page.to_string().contains(private), "leaked {private}");
    }
    // A real later install does not make startup configuration a current catalog.
    let markdown = "# Task handoff\n\nPerform the **mailbox** workflow.";
    let mut later = original.content.clone();
    later.playbook.purpose = "Later installation, not loaded startup configuration".into();
    later.source.digest =
        aq_playbook_authoring::source::artifact_source_digest(&later.source.header, markdown);
    let later = Artifact::seal(later).unwrap();
    runtime.driver.install(later.clone()).await.unwrap();
    let (_, after) = read(&app, "owner@localhost", "").await;
    assert_eq!(after["items"], page["items"]);
    assert!(!after.to_string().contains(&later.digest));
    // Block actual component snapshot reads. Metadata only authorizes against
    // AQ's existing public namespace/user owner, then copies the <=4 startup rows.
    let pool = s.f.db.pool().await;
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE aq_playbooks.namespaces IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    // The lock is held until the end: a read that waited for it would never return.
    let (status, unlocked_read) = read(&app, "owner@localhost", "").await;
    assert_eq!(status, 200);
    assert_eq!(unlocked_read["items"], page["items"]);
    let graph_path =
        |artifact: &str| format!("/api/playbooks/inspection/definitions/{artifact}/graph");
    let unknown = format!("sha256:{}", "0".repeat(64));
    sqlx::query("INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,commands,events,capabilities,facts,markdown,revision,updated_at_ms) VALUES('test-handoff','registered','test-handoff','project','Task handoff','routing_classification','[]','[]','[]','[]','Draft, never compiled',2,1)")
        .execute(&pool)
        .await
        .unwrap();
    for pin in [&later.digest, &unknown] {
        sqlx::query("INSERT INTO playbook_authoring_runs(source_id,source_revision,source_digest,facts_digest,record_digest,status,artifact_digest,artifact,markdown,created_at_ms) VALUES('test-handoff',1,$1,$1,$1,'saved',$2,$3,$4,1)")
            .bind(aq_playbook_authoring::source::source_digest(markdown))
            .bind(pin)
            .bind(serde_json::to_value(&later).unwrap())
            .bind(markdown)
            .execute(&pool)
            .await
            .unwrap();
    }
    let (status, compiled) = get(&app, "owner@localhost", &graph_path(&later.digest)).await;
    assert_eq!(status, 200, "{compiled}");
    assert_eq!(compiled["api_version"], "playbooks-definition-graph-1");
    assert_eq!(compiled["artifact"], later.digest);
    assert_eq!(compiled["namespace"], page["namespace"]);
    assert_eq!(compiled["description_markdown"], markdown);
    assert!(compiled["step_facts"].is_object());
    assert!(compiled.get("step_inspection").is_none());
    assert!(!compiled.to_string().contains("Draft, never compiled"));
    assert_eq!(
        compiled["graph"],
        serde_json::to_value(aq_server::playbooks::inspection::playbook_view::graph(
            &later.content.playbook
        ))
        .unwrap()
    );
    let (_, unknown) = get(&app, "owner@localhost", &graph_path(&unknown)).await;
    assert_eq!(unknown["graph"], Value::Null);
    assert!(unknown.get("description_markdown").is_none());
    assert!(unknown.get("step_inspection").is_none());
    assert_eq!(
        get(&app, "owner@localhost", &graph_path("bad-digest"))
            .await
            .0,
        400
    );
    assert_eq!(
        get(
            &app,
            "owner@localhost",
            &format!(
                "{}?project_id={}",
                graph_path(&later.digest),
                Uuid::new_v4()
            )
        )
        .await
        .0,
        404
    );
    lock.rollback().await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn loaded_definitions_refuse_foreign_scope_roles_unknown_query_and_absent_runtime() {
    let mut s = setup().await;
    let original: Artifact =
        serde_json::from_slice(&std::fs::read(&s.artifact_path).unwrap()).unwrap();
    let mut content = original.content.clone();
    // Legal maximum-length declarations also exercise actual 320px reflow in
    // the optional browser path; these are not mock responses or DOM overrides.
    content.playbook.id = "n".repeat(128);
    content.source.header.id = content.playbook.id.clone();
    let entry = content.playbook.entries.remove("main").unwrap();
    content
        .playbook
        .entries
        .insert("e".repeat(128), entry.clone());
    content.source.header.interfaces = BTreeSet::from(["e".repeat(128)]);
    content.dependencies.insert(
        "d".repeat(128),
        CallableDependency {
            binding: "fixture-child".into(),
            selection: DependencySelection::Exact,
            artifact: original.digest,
            interfaces: BTreeMap::from([("main".into(), entry)]),
            capabilities: content.playbook.required_capabilities.clone(),
            scope: "project".into(),
            dependencies: BTreeSet::new(),
        },
    );
    let artifact = Artifact::seal(content).unwrap();
    artifact.verify().unwrap();
    private(&s.artifact_path, serde_json::to_vec(&artifact).unwrap());
    s.f.state.config = Arc::new(toml::from_str::<Config>(&s.text).unwrap());
    let runtime = aq_server::playbooks::runtime::Runtime::start(
        &s.f.state,
        s.f.state.config.playbooks.clone().unwrap(),
    )
    .await
    .unwrap();
    let app = aq_server::build_admin_router_with_playbooks(
        s.f.state.clone(),
        Some(runtime.driver.clone()),
    );
    optional_browser(&s, &runtime).await;
    let pool = s.f.db.pool().await;
    for (email, role, expected) in [
        ("definitions-viewer@localhost", "viewer", 403),
        ("definitions-owner@localhost", "owner", 404),
    ] {
        sqlx::query("INSERT INTO users(id,email,role,issuer,subject,created_at) VALUES($1,$2,$3,'dev',$2,now())")
            .bind(Uuid::new_v4()).bind(email).bind(role).execute(&pool).await.unwrap();
        assert_eq!(read(&app, email, "").await.0, expected);
        assert_eq!(
            get(
                &app,
                email,
                &format!(
                    "/api/playbooks/inspection/definitions/{}/graph",
                    artifact.digest
                )
            )
            .await
            .0,
            expected
        );
        assert!(!capability(&app, email).await);
    }
    assert_eq!(
        read(
            &app,
            "owner@localhost",
            &format!("?project_id={}", Uuid::new_v4())
        )
        .await
        .0,
        404
    );
    // Axum's malformed-query rejection is not a success/empty definition set.
    let response = app
        .clone()
        .oneshot(
            Request::get("/api/playbooks/inspection/loaded-definitions?limit=25")
                .header("x-aq-dev-email", "owner@localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    sqlx::query("UPDATE users SET role='viewer' WHERE id=$1")
        .bind(s.f.actor)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(read(&app, "owner@localhost", "").await.0, 403);
    sqlx::query("UPDATE users SET role='owner' WHERE id=$1")
        .bind(s.f.actor)
        .execute(&pool)
        .await
        .unwrap();
    runtime.shutdown().await.unwrap();
    let plain = aq_server::build_admin_router(s.f.state.clone());
    assert!(!capability(&plain, "owner@localhost").await);
    let response = plain
        .oneshot(
            Request::get("/api/playbooks/inspection/loaded-definitions")
                .header("x-aq-dev-email", "owner@localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
}

/// Optional actual compiled-browser path. It reuses this configured protected
/// fixture and never requires a sibling UI, Node or browser in ordinary tests.
async fn optional_browser(s: &Setup, runtime: &aq_server::playbooks::runtime::Runtime) {
    let Some(script) = std::env::var_os("AQ_TEST_LOADED_DEFINITIONS_BROWSER_SCRIPT") else {
        assert!(std::env::var_os("AQ_TEST_LOADED_DEFINITIONS_DASHBOARD_DIR").is_none());
        return;
    };
    let bundle = std::env::var_os("AQ_TEST_LOADED_DEFINITIONS_DASHBOARD_DIR")
        .expect("loaded definition browser requires explicit compiled assets");
    let assets = aq_server::dashboard_assets::DashboardAssets::load(Path::new(&bundle)).unwrap();
    let bundle_digest = assets.digest().to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mut state = s.f.state.clone();
    let mut config = (*state.config).clone();
    config.server.public_origin = origin.clone();
    state.config = Arc::new(config);
    let app = aq_server::build_admin_router_with_dashboard_and_policy_owners(
        state,
        Some(runtime.driver.clone()),
        Some(runtime.reviews.clone()),
        Arc::new(assets),
    );
    let artifact: Artifact =
        serde_json::from_slice(&std::fs::read(&s.artifact_path).unwrap()).unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut browser = tokio::process::Command::new("node")
        .arg(script)
        .env("AQ_LIVE_URL", origin)
        .env("AQ_LIVE_LOADED_ARTIFACT", artifact.digest)
        .env("AQ_LIVE_BUNDLE_MANIFEST_SHA256", bundle_digest)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(30), browser.wait()).await;
    server.abort();
    assert!(
        result
            .expect("bounded loaded definition browser probe")
            .unwrap()
            .success()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inert_development_startup_and_quanta_create_no_work_or_delivery() {
    let mut s = setup().await;
    let artifact = development_definition::artifact();
    assert!(artifact.content.registry.commands.is_empty());
    assert!(artifact.content.playbook.required_capabilities.is_empty());
    assert!(artifact.content.playbook.triggers.is_empty());
    private(&s.artifact_path, serde_json::to_vec(&artifact).unwrap());
    // The finite grant schema requires one capability and recipient; this
    // read-only capability is unused by the command-free Return definition.
    s.text = s
        .text
        .replace(
            "capabilities=[\"message.send\"]",
            "capabilities=[\"operation.get\"]",
        )
        .replace("drive_interval_ms=250", "drive_interval_ms=60000");
    s.f.state.config = Arc::new(toml::from_str::<Config>(&s.text).unwrap());
    let pool = s.f.db.pool().await;
    let tables = [
        "execution_attempts",
        "mailbox_messages",
        "mailbox_operations",
        "notification_messages",
        "notification_deliveries",
        "human_decision_requests",
        "agent_graph_operations",
    ];
    let mut before = Vec::new();
    for table in tables {
        before.push(
            sqlx::query_scalar::<_, i64>(&format!("SELECT count(*) FROM {table}"))
                .fetch_one(&pool)
                .await
                .unwrap(),
        );
    }
    let runtime = aq_server::playbooks::runtime::Runtime::start(
        &s.f.state,
        s.f.state.config.playbooks.clone().unwrap(),
    )
    .await
    .unwrap();
    for _ in 0..2 {
        let result = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match runtime.driver.quantum().await {
                    Err(Error::Overloaded) => tokio::task::yield_now().await,
                    result => break result,
                }
            }
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result["admissions_checked"], 0);
        assert_eq!(result["events_checked"], 0);
        assert_eq!(result["tick"]["transitions"], 0);
    }
    let runs = runtime
        .driver
        .inspect_runs(s.f.actor, Default::default())
        .await
        .unwrap();
    assert!(runs.items.is_empty());
    assert!(
        runtime
            .driver
            .service
            .inspect_admissions(s.f.actor, None, 25)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    for table in ["playbook_admissions", "playbook_effects", "playbook_outbox"] {
        let count: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM {table} WHERE namespace_id=$1"
        ))
        .bind(s.namespace)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "unexpected work in {table}");
    }
    for (table, expected) in tables.into_iter().zip(before) {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(&format!("SELECT count(*) FROM {table}"))
                .fetch_one(&pool)
                .await
                .unwrap(),
            expected,
            "unexpected change to {table}"
        );
    }
    let binding = runtime.driver.inspect_binding("mail".into()).await.unwrap();
    assert_eq!(binding["artifact"], artifact.digest);
    assert_eq!(binding["revision"], 1);
    let page = runtime
        .driver
        .inspect_loaded_definitions(s.f.actor, Default::default())
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].name, "development-inspection-only");
    let app = aq_server::build_admin_router_with_policy_owners(
        s.f.state.clone(),
        Some(runtime.driver.clone()),
        Some(runtime.reviews.clone()),
    );
    let response = app
        .oneshot(
            Request::get("/api/reviews/decisions")
                .header("x-aq-dev-email", "owner@localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let inbox: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(inbox["items"], json!([]));
    runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dashboard_search_loaded_definition_uses_true_name_and_source_digest() {
    let mut s = setup().await;
    let original: Artifact =
        serde_json::from_slice(&std::fs::read(&s.artifact_path).unwrap()).unwrap();
    let mut content = original.content;
    content.playbook.purpose = "example public purpose".into();
    let artifact = Artifact::seal(content).unwrap();
    private(&s.artifact_path, serde_json::to_vec(&artifact).unwrap());
    s.f.state.config = Arc::new(toml::from_str::<Config>(&s.text).unwrap());
    let runtime = aq_server::playbooks::runtime::Runtime::start(
        &s.f.state,
        s.f.state.config.playbooks.clone().unwrap(),
    )
    .await
    .unwrap();
    let app = aq_server::build_admin_router_with_playbooks(
        s.f.state.clone(),
        Some(runtime.driver.clone()),
    );
    let response = app
        .clone()
        .oneshot(
            Request::get("/api/v1/search?q=example&types=playbook")
                .header("x-aq-dev-email", "owner@localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let group = body["data"]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["type"] == "playbook")
        .unwrap();
    assert_eq!(group["hits"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(group["hits"][0]["ref"]["id"], artifact.content.playbook.id);
    assert_eq!(
        group["hits"][0]["ref"]["revision"],
        artifact.content.source.digest
    );
    assert_eq!(group["hits"][0]["excerpt"], "example public purpose");
    assert!(
        body["data"]["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["source"] == "playbook"
                && s["coverage"]["reason"] == "loaded_startup_definitions_only")
    );
    let response = app
        .oneshot(
            Request::get(format!(
                "/api/v1/search?q=example&types=playbook&scope=project:{}",
                Uuid::new_v4()
            ))
            .header("x-aq-dev-email", "owner@localhost")
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(
        body["data"]["groups"]
            .as_array()
            .unwrap()
            .iter()
            .all(|g| g["hits"].as_array().unwrap().is_empty())
    );
    runtime.shutdown().await.unwrap();
}
