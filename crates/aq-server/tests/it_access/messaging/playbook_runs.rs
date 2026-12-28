//! Real task credentials, durable admissions and a protected engine; no wall-clock waits.
use super::*;
use aq_server::playbooks::{
    domain::Namespace, driver::Driver, host_adapters::GatewayGraph, service::Service,
};
use std::{collections::BTreeSet, time::Duration};

fn protected_factory(
    url: String,
) -> impl FnOnce() -> std::result::Result<
    aq_playbook_host::postgres_storage::PostgresStorage,
    aq_playbook_host::Error,
> + Send
+ 'static {
    move || {
        let mut config: aq_playbook_host::postgres_client::Config =
            url.parse().map_err(|_| aq_playbook_host::Error::Invalid)?;
        config.connect_timeout(Duration::from_secs(2));
        let client = config
            .connect(aq_playbook_host::postgres_client::NoTls)
            .map_err(|_| aq_playbook_host::Error::Unknown)?;
        let keys = aq_playbook_host::postgres_storage::ProtectionKeyring::new(
            "fixture",
            std::collections::BTreeMap::from([("fixture".into(), [11_u8; 32])]),
        )
        .unwrap();
        aq_playbook_host::protected::storage(
            client,
            keys,
            Duration::from_secs(2),
            Duration::from_millis(100),
        )
    }
}
fn pure_artifact() -> aq_playbook_host::model::Artifact {
    use aq_playbook_host::model::*;
    use std::collections::BTreeMap;
    Artifact::seal(ArtifactContent {
        format_version: 1,
        compiler: "synthetic AQ13 pure admission fixture".into(),
        source: SourceBinding {
            digest: hash_bytes(b"synthetic immutable pure source"),
            header: SourceHeader {
                format_version: 1,
                id: "pure".into(),
                scope: "project".into(),
                interfaces: BTreeSet::from(["main".into()]),
                definitions: BTreeSet::new(),
            },
        },
        playbook: Playbook {
            id: "pure".into(),
            purpose: "atomic admission proof, no host effects".into(),
            scope: "project".into(),
            entries: BTreeMap::from([(
                "main".into(),
                EntryPoint {
                    input: Schema::Null,
                    outcomes: BTreeMap::from([("ok".into(), Schema::string(32))]),
                    start: "done".into(),
                },
            )]),
            steps: BTreeMap::from([(
                "done".into(),
                Step {
                    op: Operation::Return {
                        outcome: "ok".into(),
                        output: Expr::literal(json!("finished")),
                    },
                    edges: BTreeMap::new(),
                    on_error: None,
                },
            )]),
            triggers: vec![],
            limits: Limits::default(),
            required_capabilities: BTreeSet::new(),
        },
        registry: Registry::default(),
        dependencies: BTreeMap::new(),
        definitions: BTreeMap::new(),
        source_map: BTreeMap::new(),
    })
    .unwrap()
}

const RUN_COMMANDS: [&str; 3] = [
    "playbook.run.start",
    "playbook.run.wait",
    "playbook.run.show",
];

#[tokio::test]
async fn unprovisioned_grants_never_publish_or_authorize_run_commands() {
    let e = setup().await;
    let (status, listing) = send(&e.app, "/api/v1/commands?all=true", Some(&e.token), None).await;
    assert_eq!(status, StatusCode::OK);
    for name in RUN_COMMANDS {
        assert!(
            listing["commands"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c["name"] != name)
        );
        assert!(
            listing["unavailable"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == name && c["reason"] == "grant_missing")
        );
        let (status, error) = send(
            &e.app,
            &format!("/api/v1/commands/{name}"),
            Some(&e.token),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {error}");
        assert_eq!(error["code"], "grant_missing");
    }
}

#[tokio::test]
async fn task_starts_waits_and_observes_only_own_project_runs() {
    // The legacy provision fixture seals only explicit grants. Match the
    // coding grants that native offers resolve for a project without overrides.
    let e = setup_with(Some(json!(aq_agent_grants::resolve::default_coding()))).await;
    let project: Uuid = serde_json::from_value(e.binding["project_id"].clone()).unwrap();
    let task: Uuid = serde_json::from_value(e.binding["task_id"].clone()).unwrap();
    let workspace: Uuid = serde_json::from_value(e.binding["workspace_id"].clone()).unwrap();
    let owner: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE role='owner' LIMIT 1")
        .fetch_one(&e.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}') ON CONFLICT(project_id) DO NOTHING")
        .bind(project).bind(json!({"graph_workspace_id":workspace})).execute(&e.pool).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let keyfile = dir.path().join("key");
    std::fs::write(&keyfile, [9_u8; 32]).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&keyfile, std::fs::Permissions::from_mode(0o600)).unwrap();
    let keys = aq_server::protected_storage::Keyring::load(
        &aq_server::protected_storage::ProtectionConfig {
            active_key_id: "test".into(),
            keys: vec![aq_server::protected_storage::KeyFile {
                id: "test".into(),
                file: keyfile,
            }],
        },
    )
    .unwrap();
    let service = Service::new_host5(
        &e.state,
        Namespace {
            namespace_id: Uuid::new_v4(),
            generation: 1,
            name: "task-runs".into(),
            workspace_id: workspace,
            project_id: project,
            owner_user_id: owner,
        },
        Arc::new(keys),
        Arc::new(GatewayGraph(e.state.agent_access.clone().unwrap())),
    )
    .await
    .unwrap();
    service.initialize(owner).await.unwrap();
    let mut url = reqwest::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    assert!(matches!(url.host_str(), Some("127.0.0.1" | "localhost")));
    url.set_path(e.db.options().get_database().unwrap());
    let driver = Arc::new(
        Driver::start(
            service.clone(),
            aq_playbook_host::Limits::default(),
            protected_factory(url.to_string()),
        )
        .await
        .unwrap(),
    );
    sqlx::query("INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,commands,events,capabilities,facts,markdown,revision,updated_at_ms,project_id) VALUES('test-pure','registered','pure','installation','test','coding','[]','[]','[]','[]','test',1,1,$1)")
        .bind(project).execute(&e.pool).await.unwrap();
    let artifact = pure_artifact();
    let digest = artifact.digest.clone();
    sqlx::query("INSERT INTO playbook_authoring_runs(source_id,source_revision,source_digest,facts_digest,record_digest,status,active,artifact_digest,artifact,created_at_ms,finished_at_ms) VALUES('test-pure',1,$1,$1,$1,'saved',true,$2,$3,1,2)")
        .bind(aq_playbook_authoring::source_digest("test")).bind(&digest).bind(json!(artifact)).execute(&e.pool).await.unwrap();
    let scoped = aq_playbook_authoring::scoped_activations::binding(project, "pure");
    assert!(driver.inspect_binding(scoped.clone()).await.is_err());
    e.state.internal_work.test_engine(driver.clone());
    let command = |name: &str| format!("/api/v1/commands/{name}");
    let (status, listing) = send(&e.app, "/api/v1/commands", Some(&e.token), None).await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    for name in RUN_COMMANDS {
        assert!(
            listing["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == name && c["scope"] == "project:self"),
            "{listing}"
        );
    }

    let request = json!({"params":{"playbook_id":"test-pure"},"operation_id":Uuid::new_v4()});
    let (status, started) = send(
        &e.app,
        &command("playbook.run.start"),
        Some(&e.token),
        Some(request.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_eq!(started["started_by_task"], json!(task));
    let (status, replay) = send(
        &e.app,
        &command("playbook.run.start"),
        Some(&e.token),
        Some(request.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(started, replay);
    let run = started["run_id"].as_str().unwrap();
    let retained: (Uuid, i64) = sqlx::query_as(
        "SELECT started_by_task,run_depth FROM playbook_admissions WHERE receipt->>'run_id'=$1",
    )
    .bind(run)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(retained, (task, 1));
    let (grant, key): (Uuid, String) = sqlx::query_as(
        "SELECT grant_id, engine_key FROM playbook_admissions WHERE receipt->>'run_id'=$1",
    )
    .bind(run)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert!(key.contains("/manual/") && key.ends_with(&format!("/project/{project}")));
    assert!(driver.inspect_binding(scoped.clone()).await.is_err());
    assert!(driver.inspect_binding("pure".into()).await.is_err());
    let wait = json!({"params":{"run_id":run,"timeout_ms":0}});
    let (status, waiting) = send(
        &e.app,
        &command("playbook.run.wait"),
        Some(&e.token),
        Some(wait.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{waiting}");
    assert_eq!(waiting["status"], "running", "{waiting}");
    assert_eq!(waiting["outcome"], Value::Null);
    assert_eq!(waiting["output"], Value::Null);
    assert!(waiting["run_status"].is_string(), "{waiting}");
    assert_eq!(waiting["requested_timeout_ms"], 0);
    assert_eq!(waiting["applied_timeout_ms"], 0);
    assert_eq!(waiting["capped"], false);
    driver.quantum().await.unwrap();
    let (status, ended) = send(
        &e.app,
        &command("playbook.run.wait"),
        Some(&e.token),
        Some(wait),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ended}");
    assert_eq!(ended["status"], "completed");
    assert_eq!(ended["outcome"], "ok");
    assert_eq!(ended["output"], "finished");

    // Child source rows carry no project. They inherit their parent's
    // visibility and may be started without assigning either source a role.
    let mut child = pure_artifact().content;
    child.playbook.id = "pure.child".into();
    child.source.header.id = child.playbook.id.clone();
    let child = aq_playbook_host::model::Artifact::seal(child).unwrap();
    sqlx::query("INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,commands,events,capabilities,facts,parent_source_id,child_name,revision,updated_at_ms) VALUES('test-child','registered','pure.child','installation','test','coding','[]','[]','[]','[]','test-pure','child',1,1)")
        .execute(&e.pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_authoring_runs(source_id,source_revision,source_digest,facts_digest,record_digest,status,active,artifact_digest,artifact,created_at_ms,finished_at_ms,parent_run_id) SELECT 'test-child',1,source_digest,facts_digest,record_digest,'saved',true,$1,$2,1,2,id FROM playbook_authoring_runs WHERE source_id='test-pure' AND active")
        .bind(&child.digest).bind(json!(child)).execute(&e.pool).await.unwrap();
    let child_request =
        || json!({"params":{"playbook_id":"test-child"},"operation_id":Uuid::new_v4()});
    let (status, started_child) = send(
        &e.app,
        &command("playbook.run.start"),
        Some(&e.token),
        Some(child_request()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started_child}");
    assert_ne!(started_child["run_id"], started["run_id"]);
    assert!(
        driver
            .inspect_binding(aq_playbook_authoring::scoped_activations::binding(
                project,
                "pure.child"
            ))
            .await
            .is_err()
    );

    // An unassigned server book is also callable by the owner using library
    // metadata. Neither a stale version nor a stale digest may admit a run.
    sqlx::query("UPDATE playbook_sources SET project_id=NULL WHERE id='test-pure'")
        .execute(&e.pool)
        .await
        .unwrap();
    let admin = aq_server::build_admin_router_with_playbooks(e.state.clone(), Some(driver.clone()));
    let owner_request = |revision: &str, artifact: &str| {
        let op = Uuid::new_v4();
        json!({"operation_id":op, "kind":"playbook.run.start",
            "subject":{"type":"playbook_binding","id":"test-pure","revision":revision},
            "expected_versions":{"playbook_binding":revision},
            "payload":{"operation_id":op,"project_id":project,"binding":"test-pure",
                "expected_version":revision,"artifact":artifact,"entry":"main","inputs":{}}})
    };
    for stale in [owner_request("2", &digest), owner_request("1", "outdated")] {
        let (_, response) = send(&admin, "/api/v1/actions", None, Some(stale)).await;
        assert_eq!(response["data"]["disposition"], "conflict", "{response}");
    }
    let owner_start = owner_request("1", &digest);
    let (status, response) = send(&admin, "/api/v1/actions", None, Some(owner_start.clone())).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["data"]["disposition"], "confirmed", "{response}");
    let owner_run = &response["data"]["affected_entities"][0]["id"];
    assert_ne!(owner_run, &started["run_id"]);
    let (_, replay) = send(&admin, "/api/v1/actions", None, Some(owner_start)).await;
    assert_eq!(&replay["data"]["affected_entities"][0]["id"], owner_run);
    let owner_task: Option<Uuid> = sqlx::query_scalar(
        "SELECT started_by_task FROM playbook_admissions WHERE receipt->>'run_id'=$1",
    )
    .bind(owner_run.as_str().unwrap())
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(owner_task, None);
    assert!(driver.inspect_binding(scoped.clone()).await.is_err());

    // A retained work.ensure receipt ties this task to its creating run.
    sqlx::query("INSERT INTO playbook_effects(namespace_id,generation,intent_id,run_id,command_name,request_digest,command_fingerprint,input_digest,grant_id,grant_revision,operation_id,status,receipt,created_at_ms) VALUES($1,1,'created-task',$2,'work.ensure',$3,$3,$3,$4,1,$5,'ensured',$6,1)")
        .bind(service.namespace.namespace_id).bind(run).bind("a".repeat(64)).bind(grant).bind(Uuid::new_v4())
        .bind(json!({"subject":{"id":task,"revision":1}})).execute(&e.pool).await.unwrap();
    sqlx::query("INSERT INTO scoped_playbook_settings(key,value) VALUES('global.playbooks.max_run_depth','1') ON CONFLICT(key) DO UPDATE SET value='1'").execute(&e.pool).await.unwrap();
    let (status, refused) = send(
        &e.app,
        &command("playbook.run.start"),
        Some(&e.token),
        Some(json!({"params":{"playbook_id":"test-pure"}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("global.playbooks.max_run_depth")
    );
    sqlx::query(
        "UPDATE scoped_playbook_settings SET value='2' WHERE key='global.playbooks.max_run_depth'",
    )
    .execute(&e.pool)
    .await
    .unwrap();
    let (status, nested) = send(
        &e.app,
        &command("playbook.run.start"),
        Some(&e.token),
        Some(json!({"params":{"playbook_id":"test-pure"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{nested}");
    let depth: i64 =
        sqlx::query_scalar("SELECT run_depth FROM playbook_admissions WHERE receipt->>'run_id'=$1")
            .bind(nested["run_id"].as_str().unwrap())
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(depth, 2);
    let foreign = Uuid::new_v4();
    let mut other = request.clone();
    other["params"]["project_id"] = json!(foreign);
    assert_eq!(
        send(
            &e.app,
            &command("playbook.run.start"),
            Some(&e.token),
            Some(other)
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE playbook_admissions SET engine_key=split_part(engine_key,'/project/',1) || '/project/' || $2 WHERE receipt->>'run_id'=$1").bind(run).bind(foreign.to_string()).execute(&e.pool).await.unwrap();
    assert_eq!(
        send(
            &e.app,
            &command("playbook.run.show"),
            Some(&e.token),
            Some(json!({"params":{"run_id":run}}))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    sqlx::query("UPDATE playbook_sources SET project_id=$1 WHERE id='test-pure'")
        .bind(foreign)
        .execute(&e.pool)
        .await
        .unwrap();
    assert_eq!(
        send(
            &e.app,
            &command("playbook.run.start"),
            Some(&e.token),
            Some(request.clone())
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &e.app,
            &command("playbook.run.start"),
            Some(&e.token),
            Some(child_request()),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    sqlx::query("UPDATE playbook_sources SET deleted_at_ms=3 WHERE id='test-child'")
        .execute(&e.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE playbook_sources SET project_id=NULL WHERE id='test-pure'")
        .execute(&e.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO scoped_playbook_settings(key,value) VALUES('global.playbooks.max_run_depth','0') ON CONFLICT(key) DO UPDATE SET value='0'").execute(&e.pool).await.unwrap();
    let (status, refused) = send(
        &e.app,
        &command("playbook.run.start"),
        Some(&e.token),
        Some(request),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("global.playbooks.max_run_depth")
    );
    // A server-scope playbook gets one activation per assigned project.
    // Pure artifacts must never acquire the compiler's host catalog.
    let foreign_workspace = Uuid::new_v4();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')")
        .bind(foreign).bind(json!({"graph_workspace_id":foreign_workspace})).execute(&e.pool).await.unwrap();
    let foreign_binding = aq_playbook_authoring::scoped_activations::binding(foreign, "pure");
    sqlx::query("INSERT INTO scoped_playbook_settings(key,value) VALUES('global.playbooks.delivery',to_jsonb('test-pure'::text)) ON CONFLICT(key) DO UPDATE SET value=EXCLUDED.value")
        .execute(&e.pool).await.unwrap();
    driver.quantum().await.unwrap();
    driver.inspect_binding(scoped.clone()).await.unwrap();
    driver
        .inspect_binding(foreign_binding.clone())
        .await
        .unwrap();
    let grants: Vec<(Uuid, serde_json::Value)> = sqlx::query_as("SELECT grant_id,scope FROM playbook_project_grants JOIN playbook_grants USING(grant_id) WHERE source_id='test-pure' AND namespace_id=$1 AND revoked_at_ms IS NULL")
        .bind(service.namespace.namespace_id).fetch_all(&e.pool).await.unwrap();
    assert_eq!(grants.len(), 2);
    for (id, scope) in &grants {
        let (p, w) = if *id == grant {
            (project, workspace)
        } else {
            (foreign, foreign_workspace)
        };
        assert_eq!(scope["project_id"], json!(p));
        assert_eq!(scope["workspace_id"], json!(w));
        assert_eq!(scope["capabilities"], json!([]));
    }
    assert!(grants.iter().any(|(id, _)| *id == grant));
    sqlx::query("DELETE FROM scoped_playbook_settings WHERE key='global.playbooks.delivery'")
        .execute(&e.pool)
        .await
        .unwrap();
    driver.quantum().await.unwrap();
    assert!(driver.inspect_binding(scoped).await.is_err());
    assert!(driver.inspect_binding(foreign_binding).await.is_err());
    let retained: bool =
        sqlx::query_scalar("SELECT revoked_at_ms IS NULL FROM playbook_grants WHERE grant_id=$1")
            .bind(grant)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert!(retained, "an assignment change must preserve admitted runs");
    driver.stop().await.unwrap();
}
