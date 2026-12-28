//! The same server instance must discover a project, including a fresh Graph
//! workspace, manual and scheduled execution settings, and Git grant enrollment.
use super::*;
use aq_delivery::{project_execution, repository_onboarding::derived};
use aq_server::{
    agent_access::{AgentAccessConfig, Runtime},
    profiled_execution::{config::ProfiledConfig, policies},
    terminal::{
        config::Loaded,
        protection::{KeyFile, Keyring, ProtectionConfig},
    },
};
use std::os::unix::fs::PermissionsExt;

pub(super) const PATH: &str = "/api/repositories/projects";
pub(super) const OWNER: &str = "owner@localhost";

pub(super) fn request_body(op: Uuid, mode: &str) -> Value {
    json!({"operation_id":op,"mode":mode,"name":"Widgets",
        "github":{"owner":"acme","name":"widgets"},"credential_profile":"acme-token",
        "default_role":"developer","default_intelligence":common::roles::DEFAULT_LEVEL,
        "environment":common::roles::ENVIRONMENT})
}

pub(super) async fn project_fixture() -> Onboarding {
    let o = onboarding().await;
    o.fake.lock().unwrap().allow_profiles = true;
    execution(o).await
}

async fn execution(mut o: Onboarding) -> Onboarding {
    let path = o._dir.path().join("terminal-key");
    std::fs::write(&path, [11u8; 32]).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let config = Arc::make_mut(&mut o.state.config);
    config.terminals = Some(Arc::new(Loaded {
        keyring: Keyring::load(&ProtectionConfig {
            active_key_id: "fixture".into(),
            keys: vec![KeyFile {
                id: "fixture".into(),
                file: path,
            }],
        })
        .unwrap(),
        epoch_input: false,
        runtime_id: Uuid::new_v4(),
        runtime: Default::default(),
    }));
    config.profiled_execution = Some(Arc::new(ProfiledConfig {
        revision: 1,
        qualified_runtimes: vec![],
        projects: vec![],
        definition_bodies: vec![],
    }));
    let delivery = config.delivery.get_or_insert_with(|| {
        serde_json::from_value(json!({
            "github":{"app_id":42,"private_key_file":o._dir.path().join("github-key"),
            "installations":[{"owner":"acme","installation_id":42}]}
        }))
        .unwrap()
    });
    delivery.git_http_socket = Some(o._dir.path().join("git-http.sock"));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let workspaces = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
    let created = workspaces.clone();
    let graph = Router::new()
        .route(
            "/v1/workspaces/{workspace}/provision",
            post(move |Path(id): Path<Uuid>, headers: HeaderMap| async move {
                assert_eq!(
                    headers["authorization"],
                    "Bearer synthetic-project-read-token-0000000000000000"
                );
                created.lock().unwrap().insert(id);
                ([("X-AQ-Graph-API-Version", "1")], Json(json!({"ok":true})))
            }),
        )
        .route(
            "/v1/workspaces/{workspace}/nodes",
            get(move |Path(id): Path<Uuid>| async move {
                assert!(workspaces.lock().unwrap().contains(&id));
                (
                    [("X-AQ-Graph-API-Version", "1")],
                    Json(json!({"items":[],"next_cursor":null})),
                )
            }),
        );
    o._tasks.push(tokio::spawn(async move {
        axum::serve(listener, graph).await.unwrap()
    }));
    o.state.agent_access = Some(Arc::new(
        Runtime::new(&AgentAccessConfig {
            graph_url: format!("http://{address}"),
            graph_token_file: o.env._dir.path().join("graph-token"),
            credential_ttl_ms: 10000,
            mutation_actor_id: None,
        })
        .await
        .unwrap(),
    ));
    policies::install(&o.state).await.unwrap();
    o.app = aq_server::build_admin_router(o.state.clone());
    o
}

#[tokio::test]
async fn owner_registers_existing_repository_without_restart_then_configures_and_removes_it() {
    let o = project_fixture().await;
    let op = Uuid::new_v4();
    let id = derived(op, "project");
    let body = request_body(op, "existing");
    let (status, options) = call(&o.app, PATH, None, OWNER).await;
    assert_eq!(status, StatusCode::OK, "{options}");
    assert_eq!(options["owners"], json!(["acme"]));
    assert_eq!(options["profiles"], json!(["acme-token"]));
    assert_eq!(options["app_creation"], false);
    assert_eq!(options["unavailable"], Value::Null);
    assert!(!options.to_string().contains(SECRET));
    for request in [None, Some(body.clone())] {
        assert_eq!(
            call(&o.app, PATH, request, "viewer@localhost").await.0,
            StatusCode::FORBIDDEN
        );
    }
    let mut invalid = body.clone();
    invalid["github"]["name"] = json!("https://github.com/impostor/repo");
    assert_eq!(
        call(&o.app, PATH, Some(invalid), OWNER).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(rows(&o).await, 0);
    let (status, saved) = call(&o.app, PATH, Some(body.clone()), OWNER).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["project_id"], json!(id), "{saved}");
    assert_eq!(saved["default_branch"], "trunk");
    assert_eq!(saved["execution"], true, "{saved}");
    assert_eq!(call(&o.app, PATH, Some(body), OWNER).await.1, saved);
    assert_eq!(o.fake.lock().unwrap().registers.len(), 1);
    // Reinstall the unchanged vault and rebuild the router as on restart.
    policies::install(&o.state).await.unwrap();
    let restarted = aq_server::build_admin_router(o.state.clone());
    let (_, list) = call(&restarted, "/api/projects", None, OWNER).await;
    assert_eq!(list["execution"][id.to_string()], true, "{list}");
    let mut binding = list["items"][0]["binding"].clone();
    assert_eq!(
        binding["publication"],
        json!({"mode":"pull_request","target":"refs/heads/trunk"})
    );
    assert_eq!(
        binding["graph_workspace_id"],
        json!(derived(op, "workspace"))
    );
    assert_eq!(
        binding["ceilings"]["permissions"][0]["scope_reference"],
        format!("project:{id}")
    );
    let policy = project_execution::entry::<Value>(&o.env.pool, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(policy.policy["source"]["reference"], "refs/heads/trunk");
    assert_eq!(policy.revision, 1);
    assert!(
        project_execution::enrolled(&o.env.pool, None)
            .await
            .unwrap()
            .contains(&id)
    );
    assert_eq!(
        call(
            &o.app,
            PATH,
            Some(request_body(Uuid::new_v4(), "existing")),
            OWNER
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    // A delivery grant is valid only for an explicit enrollment on the bound generation.
    for patch in [
        json!({"project_delivery":false}),
        json!({"binding_generation":2}),
    ] {
        let mut tx = o.env.pool.begin().await.unwrap();
        sqlx::query(
            "UPDATE repository_onboardings SET state=state || $1::jsonb WHERE operation_id=$2",
        )
        .bind(patch)
        .bind(op)
        .execute(&mut *tx)
        .await
        .unwrap();
        assert!(
            project_execution::enrolled(&mut *tx, Some(id))
                .await
                .unwrap()
                .is_empty()
        );
        tx.rollback().await.unwrap();
    }
    let (status, agents) = call(&o.app, "/api/manual-agents", None, OWNER).await;
    assert_eq!(status, StatusCode::OK, "{agents}");
    assert!(
        agents["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == json!(id))
    );
    binding["name"] = json!("Widgets test");
    let change = json!({"operation_id":Uuid::new_v4(),"expected_revision":1,"binding":binding});
    let project = format!("/api/projects/{id}");
    let (status, edited) = call(&o.app, &project, Some(change), OWNER).await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["record"]["binding"]["name"], "Widgets test");
    let stop = json!({"operation_id":Uuid::new_v4(),"expected_revision":2});
    let (status, stopped) = call(&o.app, &format!("{project}/disable"), Some(stop), OWNER).await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    assert!(
        project_execution::enrolled(&o.env.pool, Some(id))
            .await
            .unwrap()
            .is_empty()
    );
    let delete = json!({"operation_id":Uuid::new_v4(),"expected_revision":3,"reason":"End of disposable qualification"});
    let (status, removed) = call(&o.app, &format!("{project}/delete"), Some(delete), OWNER).await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    let (_, items) = call(&o.app, "/api/projects", None, OWNER).await;
    assert_eq!(items["items"], json!([]));
    assert_eq!(
        call(&o.app, &project, None, OWNER).await.1["binding"]["name"],
        "Widgets test"
    );
    assert_eq!(rows(&o).await, 1);
    assert!(
        project_execution::entry::<Value>(&o.env.pool, id)
            .await
            .unwrap()
            .is_none()
    );
    let (_, manual) = call(&o.app, "/api/manual-agents", None, OWNER).await;
    assert_eq!(manual["projects"], json!([]));
    // Deleting an AQ project preserves the remote and permits a new binding.
    let again = Uuid::new_v4();
    let (status, rebound) = call(&o.app, PATH, Some(request_body(again, "existing")), OWNER).await;
    assert_eq!(status, StatusCode::OK, "{rebound}");
    assert_eq!(rebound["execution"], true, "{rebound}");
    assert_eq!(rebound["project_id"], json!(derived(again, "project")));
    assert_eq!(rows(&o).await, 2);
    let (_, list) = call(&o.app, "/api/projects", None, OWNER).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        list["items"][0]["binding"]["project_id"],
        rebound["project_id"]
    );
}

#[tokio::test]
async fn owner_registration_retries_creation_without_duplicate_github_writes() {
    let o = project_fixture().await;
    {
        let mut fake = o.fake.lock().unwrap();
        fake.branch = "main".into();
        fake.creation = Some(Creation {
            fail_seed: true,
            ..Creation::default()
        });
    }
    let body = request_body(Uuid::new_v4(), "create");
    let (status, first) = call(&o.app, PATH, Some(body.clone()), OWNER).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["disposition"], "incomplete", "{first}");
    assert_eq!(
        call(&o.app, "/api/projects", None, OWNER).await.1["items"],
        json!([])
    );
    let (status, saved) = call(&o.app, PATH, Some(body.clone()), OWNER).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["execution"], true, "{saved}");
    assert_eq!(saved["default_branch"], "main");
    assert_eq!(call(&o.app, PATH, Some(body), OWNER).await.1, saved);
    let fake = o.fake.lock().unwrap();
    let c = fake.creation.as_ref().unwrap();
    assert_eq!((c.posts, c.puts), (1, 1));
}

#[tokio::test]
async fn private_project_registration_uses_the_existing_app_and_host_identity() {
    let o = execution(app::configured().await).await;
    let op = Uuid::new_v4();
    let profile = aq_delivery::repository_onboarding::app::PROFILE;
    let (_, options) = call(&o.app, PATH, None, OWNER).await;
    assert_eq!(options["profiles"], json!([profile, "acme-token"]));
    assert_eq!(options["app_creation"], true);
    let mut body = request_body(op, "create");
    body["credential_profile"] = json!(profile);
    let delegated = aq_supervisor_control::read::DelegatedSupervisor {
        actor_id: Uuid::new_v4(),
        project_id: None,
    };
    let refused = aq_supervisor_control::read::DELEGATED_SUPERVISOR
        .scope(delegated, call(&o.app, PATH, Some(body.clone()), OWNER))
        .await;
    assert_eq!(refused.0, StatusCode::FORBIDDEN);
    assert_eq!(rows(&o).await, 0);
    create::arrange(
        &o,
        Creation {
            created: true,
            ..Default::default()
        },
    );
    let path = o
        ._dir
        .path()
        .join("receipts")
        .join(format!("{op}.private-repo"));
    let receipt = json!({"request":{"operation_id":op,"name":"widgets","owner":"acme","expires":123},"repository_id":741});
    std::fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
    let (status, saved) = call(&o.app, PATH, Some(body.clone()), OWNER).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["execution"], true, "{saved}");
    assert_eq!(saved["default_branch"], "main");
    assert!(
        project_execution::enrolled(&o.env.pool, None)
            .await
            .unwrap()
            .contains(&derived(op, "project"))
    );
    assert_eq!(call(&o.app, PATH, Some(body), OWNER).await.1, saved);
    assert_eq!(create::counts(&o), (0, 1));
    assert!(!saved.to_string().contains(APP_TOKEN));
}
