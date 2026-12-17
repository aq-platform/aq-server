use super::*;
use crate::playbook_authoring::answered;
use aq_playbook_authoring::builtin::{ROUTING, ROUTING_BINDING};
use aq_server::playbooks::service::PrepareRequest;

const FIRST: &str = "# Routing\n\nCall the primary route and return its result.\n\n## Primary\n\nReturn primary.\n\n## Backup\n\nReturn backup.\n";
const SECOND: &str = "# Routing\n\nCall the backup route and return its result. This replaces the primary route.\n\n## Backup\n\nReturn backup.\n";

fn returned(outcome: &str) -> Value {
    json!({"op": {"kind":"return","outcome":outcome,
        "output":{"op":"literal","value":null}}, "edges":{}, "on_error":null})
}

fn cases(outcome: &str, called: Option<&str>) -> Vec<Value> {
    (1..=5)
        .map(|index| {
            let mut case = json!({
                "name":format!("example {index}"), "situation":format!("Routing example {index}"),
                "start":{"kind":"entry","entry":"main","input":null},
                "expect":{"outcome":outcome,"calls":[]}
            });
            if let Some(name) = called {
                case["calls"] = json!({name: {"outcome":outcome,"output":null}});
            }
            case
        })
        .collect()
}

fn child(name: &str, claim: &str) -> Value {
    json!({
        "name":name, "artifact":claim,
        "draft":{
            "purpose":format!("Run the {name} route"),
            "entries":{"main":{"input":{"type":"null"},"start":"done",
                "outcomes":{name: {"type":"null"}}}},
            "steps":{"done":returned(name)}, "triggers":[], "source_map":{}
        },
        "cases":cases(name, None)
    })
}

fn outcome(include_primary: bool, broken_child: bool) -> Value {
    let claim = authoring::source_digest("synthetic agent artifact claim");
    let mut children = vec![child("backup", &claim)];
    let called = if include_primary {
        children.push(child("primary", &claim));
        "primary"
    } else {
        "backup"
    };
    if broken_child {
        children.last_mut().unwrap()["cases"][0]["expect"]["outcome"] = json!("wrong");
    }
    json!({
        "kind":"saved", "artifact":claim, "facts_digest":authoring::source_digest("synthetic facts claim"),
        "draft":{
            "entries":{"main":{"input":{"type":"null"},"start":"route",
                "outcomes":{called: {"type":"null"}, "error":{"type":"null"}}}},
            "steps":{
                "route":{"op":{"kind":"call","dependency":called,"entry":"main","mode":"wait",
                    "bind":"result","input":{"op":"literal","value":null}},
                    "edges":{called: "done", "failed":"error", "cancelled":"error"},
                    "on_error":"error"},
                "done":returned(called), "error":returned("error")
            },
            "triggers":[], "source_map":{}
        },
        "cases":cases(called, Some(called)), "children":children
    })
}

async fn request(app: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> (u16, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header("X-AQ-Request", "1")
        .header("x-aq-dev-email", "owner@localhost")
        .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn command(app: &axum::Router, name: &str, params: Value) -> (u16, Value) {
    let spec = aq_server::commands::registry().get(name).unwrap();
    let forwarded = spec
        .forward(
            spec.owner.as_ref().unwrap(),
            &aq_command_registry::CommandRequest {
                params: params.as_object().unwrap().clone(),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    request(app, forwarded.method, &forwarded.uri, forwarded.body).await
}

async fn show(app: &axum::Router) -> Value {
    let (status, view) = command(app, "playbook.source.show", json!({"source_id":ROUTING})).await;
    assert_eq!(status, 200, "{view}");
    view
}

async fn authored(state: &aq_server::AppState, actor: Uuid, markdown: &str) -> Uuid {
    let pool: &sqlx::PgPool = state.as_ref();
    let (_, revision) = aq_role_settings::routing_document(pool).await.unwrap();
    aq_role_settings::save_routing_document(
        aq_role_settings::Writer::new(pool, actor, 1).edit(revision, Uuid::new_v4()),
        markdown,
    )
    .await
    .unwrap();
    let run = authoring::author(state, ROUTING).await.unwrap().unwrap();
    authoring::task_for(pool, run).await.unwrap().unwrap()
}

async fn admit(driver: &Driver, state: &aq_server::AppState, actor: Uuid) -> String {
    let source = authoring::get(state.as_ref(), ROUTING)
        .await
        .unwrap()
        .unwrap();
    let (grant_id, grant_revision) = state
        .ensure_grant(ROUTING, &source.capabilities)
        .await
        .unwrap();
    let binding = driver
        .inspect_binding(ROUTING_BINDING.into())
        .await
        .unwrap();
    let prepared = driver
        .service
        .prepare(
            actor,
            PrepareRequest {
                request_id: Uuid::new_v4(),
                grant_id,
                grant_revision,
                binding: ROUTING_BINDING.into(),
                expected_activation_revision: binding["revision"].as_u64().unwrap(),
                entry: "main".into(),
                input: Value::Null,
            },
        )
        .await
        .unwrap();
    driver
        .admission(actor, prepared.request_id, false)
        .await
        .unwrap()
        .receipt
        .unwrap()
        .run_id
}

async fn assert_completed(driver: &Driver, root: String, child: &Value, outcome: &str) {
    let mut run = Value::Null;
    for _ in 0..12 {
        driver.quantum().await.unwrap();
        run = driver.inspect_run(root.clone()).await.unwrap()["items"][0].clone();
        if run["status"] == "completed" {
            break;
        }
    }
    assert_eq!(run["status"], "completed", "{run}");
    assert_eq!(run["outcome"], outcome);
    let child_run = run["children"][0].as_str().unwrap();
    let inspected = driver.inspect_run(child_run.into()).await.unwrap();
    assert_eq!(&inspected["items"][0]["artifact"], child, "{inspected}");
}

fn child_artifact<'a>(view: &'a Value, name: &str) -> &'a Value {
    &view["children"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap()["artifact"]
}

async fn assert_bindings(driver: &Driver, view: &Value) {
    let binding = driver
        .inspect_binding(ROUTING_BINDING.into())
        .await
        .unwrap();
    assert_eq!(binding["artifact"], view["active"]["artifact"]);
    for child in view["children"].as_array().unwrap() {
        let binding = driver
            .inspect_binding(child["binding"].as_str().unwrap().into())
            .await
            .unwrap();
        assert_eq!(binding["artifact"], child["artifact"]);
        assert_eq!(child["step_count"], 1);
        assert_eq!(child["cases"].as_array().unwrap().len(), 5);
    }
}

async fn inspect(app: &axum::Router, digest: &Value) -> Value {
    let path = format!(
        "/api/playbooks/inspection/definitions/{}/graph",
        digest.as_str().unwrap()
    );
    let (status, graph) = request(app, "GET", &path, None).await;
    assert_eq!(status, 200, "{graph}");
    graph
}

#[cfg(feature = "scoped_playbooks")]
mod scoped_restore;

async fn fixture(
    c: &crate::common::native_offer::Case,
) -> (aq_server::AppState, Arc<Driver>, axum::Router, reqwest::Url) {
    let mut state = c.env.env.state.clone();
    let (pool, actor, lineage) = (&c.env.env.pool, c.env.actor, &c.env.lineage);
    state.internal_work =
        aq_server::InternalWork::new(pool.clone(), state.clock.clone(), None, None).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let namespace = Namespace {
        namespace_id: Uuid::new_v4(),
        generation: 1,
        name: "routing-children".into(),
        workspace_id: lineage.workspace_id,
        project_id: lineage.project_id,
        owner_user_id: actor,
    };
    let graph = Arc::new(GatewayGraph(state.agent_access.clone().unwrap()));
    let service = Service::new_host2(
        &state,
        namespace,
        Arc::new(protection_keys(directory.path())),
        CatalogProfile::Host9,
        graph,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    service.initialize(actor).await.unwrap();
    let mut url = reqwest::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    url.set_path(c.env.env._db.options().get_database().unwrap());
    let driver = start_driver(service.clone(), url.clone()).await;
    state.internal_work.test_engine(driver.clone());
    let app = aq_server::build_admin_router_with_playbooks(state.clone(), Some(driver.clone()));
    let routing = authoring::builtin::routing();
    authoring::ensure_builtin(pool, &routing).await.unwrap();

<<<<<<< HEAD
    authored(&state, actor, FIRST).await;
    // This exact case has no parent call stub: it can only pass on primary.
    let exact = cases("primary", None).remove(0);
    let (status, required) = command(
        &app,
        "playbook.source.test.add",
        json!({
            "source_id":ROUTING, "playbook":"primary", "name":exact["name"],
            "situation":exact["situation"], "case":exact
        }),
    )
    .await;
    assert_eq!(status, 200, "{required}");
    let current = show(&app).await;
    let run = Uuid::parse_str(current["latest"]["internal_task_id"].as_str().unwrap()).unwrap();
=======
    (state, driver, app, url)
}

#[tokio::test]
async fn a_builtin_source_saves_calls_replaces_and_rolls_back_its_children() {
    let c = setup().await;
    let (state, driver, app, url) = fixture(&c).await;
    let (pool, actor) = (&c.env.env.pool, c.env.actor);
    let service = driver.service.clone();
    let routing = authoring::builtin::routing();
    let run = authored(&state, actor, FIRST).await;
>>>>>>> refs/remotes/central/main
    authoring::completed(&state, run, &answered(outcome(true, false)))
        .await
        .unwrap();
    let initial = show(&app).await;
    assert_eq!(initial["latest"]["status"], "saved", "{initial}");
    assert_eq!(initial["children"].as_array().unwrap().len(), 2);
    assert_eq!(
        initial["owner_tests"][0]["playbook"],
        format!("{ROUTING_BINDING}.primary")
    );
    assert_eq!(initial["owner_tests"][0]["last_result"]["passed"], true);
    assert_bindings(&driver, &initial).await;
    let (_, list) = request(&app, "GET", "/api/playbooks/sources", None).await;
    assert_eq!(list["items"][0]["children"], initial["children"]);
    let primary = child_artifact(&initial, "primary");
    let backup = child_artifact(&initial, "backup");
    let parent_graph = inspect(&app, &initial["active"]["artifact"]).await;
    assert_eq!(parent_graph["description_markdown"], FIRST);
    assert_eq!(
        &parent_graph["graph"]["steps"]["route"]["child_artifact"],
        primary
    );
    assert_eq!(
        inspect(&app, primary).await["description_markdown"],
        "## Primary\n\nReturn primary."
    );
    assert_eq!(
        inspect(&app, backup).await["description_markdown"],
        "## Backup\n\nReturn backup."
    );
    // The description and call pin remain readable when the artifact is too
    // large for the detailed step projection.
    let limits = authoring::Config {
        inspection_artifact_bytes: 1,
        owner_tests: 1,
        ..Default::default()
    };
    sqlx::query("UPDATE role_settings SET authoring_limits=$1 WHERE singleton")
        .bind(sqlx::types::Json(limits))
        .execute(pool)
        .await
        .unwrap();
    let (status, over_limit) = command(
        &app,
        "playbook.source.test.add",
        json!({
            "source_id":ROUTING, "name":"another requirement", "situation":"Do more"
        }),
    )
    .await;
    assert_eq!(status, 400, "{over_limit}");
    assert!(over_limit.to_string().contains("owner_tests"));
    let parent_graph = inspect(&app, &initial["active"]["artifact"]).await;
    assert_eq!(parent_graph["description_markdown"], FIRST);
    assert_eq!(
        &parent_graph["graph"]["steps"]["route"]["child_artifact"],
        primary
    );
    assert_eq!(
        inspect(&app, primary).await["description_markdown"],
        "## Primary\n\nReturn primary."
    );
    assert_completed(
        &driver,
        admit(&driver, &state, actor).await,
        primary,
        "primary",
    )
    .await;

    let run = authored(&state, actor, &format!("{FIRST}\nClarification.\n")).await;
    let stored = aq_internal_work::store::get(pool, run)
        .await
        .unwrap()
        .unwrap();
    let files = stored.request.agent.unwrap().files;
    for name in ["backup", "primary"] {
        for file in [
            "artifact.json",
            "draft.json",
            "source.md",
            "cases/01-example-1.json",
        ] {
            assert!(files.contains_key(&format!("previous/children/{name}/{file}")));
        }
    }
    let saved_count = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM playbook_authoring_runs WHERE status='saved'",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    };
    assert_eq!(saved_count().await, 3);
    authoring::completed(&state, run, &answered(outcome(true, true)))
        .await
        .unwrap();
    let refused = show(&app).await;
    assert_eq!(refused["latest"]["status"], "refused");
    assert!(
        refused["latest"]["refusal"]
            .as_str()
            .unwrap()
            .contains("primary")
    );
    assert_eq!(saved_count().await, 3);
    assert_bindings(&driver, &initial).await;

    assert!(
        refused["latest"]["refusal_code"]
            .as_str()
            .unwrap()
            .contains("primary:example 1")
    );
    // The owner releases the primary requirement before dropping that child.
    let (status, removed) = command(
        &app,
        "playbook.source.test.remove",
        json!({
            "source_id":ROUTING, "test_id":required["id"]
        }),
    )
    .await;
    assert_eq!(status, 200, "{removed}");

    // Admit the root before changing its family, and keep the driver paused
    // until the old child is tombstoned. The engine then follows the old pin.
    let in_flight = admit(&driver, &state, actor).await;
    let run = authored(&state, actor, SECOND).await;
    authoring::completed(&state, run, &answered(outcome(false, false)))
        .await
        .unwrap();
    let next = show(&app).await;
    assert_eq!(next["latest"]["status"], "saved", "{next}");
    assert_eq!(next["children"].as_array().unwrap().len(), 1);
    assert_bindings(&driver, &next).await;
    assert!(
        authoring::get(pool, "routing.primary")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        driver
            .inspect_binding(format!("{ROUTING_BINDING}.primary"))
            .await
            .is_err()
    );
    assert_completed(&driver, in_flight, primary, "primary").await;
    assert_completed(
        &driver,
        admit(&driver, &state, actor).await,
        child_artifact(&next, "backup"),
        "backup",
    )
    .await;

    for (method, path) in [
        ("POST", "/api/playbooks/sources/routing.backup/runs"),
        ("POST", "/api/playbooks/sources/routing.backup/rollback"),
        ("DELETE", "/api/playbooks/sources/routing.backup"),
    ] {
        let (status, body) = request(&app, method, path, None).await;
        assert_eq!(status, 409, "{body}");
    }
    let (status, body) = request(
        &app,
        "PUT",
        "/api/playbooks/sources/routing.backup/markdown",
        Some(json!({"markdown":"Own document","expected_revision":1})),
    )
    .await;
    assert_eq!(status, 409, "{body}");
    let (status, view) = command(
        &app,
        "playbook.source.rollback",
        json!({"source_id":ROUTING}),
    )
    .await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["children"], initial["children"]);
    assert_bindings(&driver, &initial).await;

    // Restoring uses the exact retained set and submits no authoring work.
    let name = "playbook.source.restore";
    let restore = json!({
        "source_id": ROUTING,
        "run": next["latest"]["run"].as_str().unwrap().parse::<i64>().unwrap(),
        "expected_artifact": initial["active"]["artifact"],
    });
    for (key, bad) in [
        ("expected_artifact", next["active"]["artifact"].clone()),
        ("run", json!(1)),
    ] {
        let mut stale = restore.clone();
        stale[key] = bad;
        let (status, reason) = command(&app, name, stale).await;
        assert_eq!(status, 409, "{reason}");
        assert_bindings(&driver, &initial).await;
    }
    let (status, view) = command(&app, name, restore.clone()).await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["active"]["artifact"], next["active"]["artifact"]);
    assert_eq!(view["children"], next["children"]);
    assert_eq!(view["latest"]["run"], next["latest"]["run"]);
    assert_bindings(&driver, &next).await;
    assert_eq!(command(&app, name, restore).await.0, 409);
    assert!(
        authoring::get(pool, "routing.primary")
            .await
            .unwrap()
            .is_none()
    );
    assert_completed(
        &driver,
        admit(&driver, &state, actor).await,
        child_artifact(&next, "backup"),
        "backup",
    )
    .await;

    driver.stop().await.unwrap();
    let restarted = start_driver(service, url).await;
    state.internal_work.test_engine(restarted.clone());
    authoring::ensure_builtin(pool, &routing).await.unwrap();
    authoring::reinstall_active(&state).await.unwrap();
    let app = aq_server::build_admin_router_with_playbooks(state, Some(restarted.clone()));
    let restored = show(&app).await;
    assert_eq!(restored["children"], next["children"]);
    assert_bindings(&restarted, &next).await;
    let (status, view) = command(
        &app,
        "playbook.source.rollback",
        json!({"source_id": ROUTING}),
    )
    .await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["children"], initial["children"]);
    assert_bindings(&restarted, &initial).await;
    restarted.stop().await.unwrap();
}
