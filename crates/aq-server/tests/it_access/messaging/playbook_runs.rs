//! Real task credentials, durable admissions and a protected engine; no wall-clock waits.
use super::*;
use aq_server::playbooks::{
    domain::{GrantScope, Namespace, Recipient},
    driver::Driver,
    service::Service,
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

#[tokio::test]
async fn task_starts_waits_and_observes_only_own_project_runs() {
    let e = setup().await;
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
    let service = Service::new(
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
    )
    .await
    .unwrap();
    service.initialize(owner).await.unwrap();
    let grant = Uuid::new_v4();
    service
        .grant(
            owner,
            grant,
            GrantScope {
                workspace_id: workspace,
                project_id: project,
                recipients: vec![Recipient::Task {
                    workspace_id: workspace,
                    project_id: project,
                    task_id: task,
                }],
                capabilities: BTreeSet::from(["message.send".into()]),
            },
            e.time.load(std::sync::atomic::Ordering::SeqCst) + 100_000,
        )
        .await
        .unwrap();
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
    driver.install(pure_artifact()).await.unwrap();
    driver
        .activate("pure".into(), pure_artifact().digest, grant, 1)
        .await
        .unwrap();
    sqlx::query("INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,commands,events,capabilities,facts,markdown,revision,updated_at_ms,project_id) VALUES('test-pure','registered','pure','installation','test','coding','[]','[]','[]','[]','test',1,1,$1)")
        .bind(project).execute(&e.pool).await.unwrap();
    e.state.internal_work.test_engine(driver.clone());
    let command = |name: &str| format!("/api/v1/commands/{name}");
    let (status, listing) = send(&e.app, "/api/v1/commands?all=true", Some(&e.token), None).await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    for name in [
        "playbook.run.start",
        "playbook.run.wait",
        "playbook.run.show",
    ] {
        assert!(
            listing["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == name),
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
    let wait = json!({"params":{"run_id":run,"timeout_ms":0}});
    let (status, waiting) = send(
        &e.app,
        &command("playbook.run.wait"),
        Some(&e.token),
        Some(wait.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{waiting}");
    assert_eq!(
        waiting,
        json!({"status":"running","outcome":null,"output":null})
    );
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
    driver.stop().await.unwrap();
}
