use super::*;
use aq_playbook_authoring::{builtin, request};
use aq_playbooks_compiler::draft;
use aq_server::{
    AppState,
    playbooks::{
        domain::GrantScope,
        driver::Driver,
        host_adapters::GatewayGraph,
        review_domain::{CatalogProfile, HOST10_CAPABILITIES, HOST10_DELIVERY_CAPABILITIES},
        service::{Namespace, Service},
    },
    protected_storage::{KeyFile, Keyring, ProtectionConfig},
};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    routing::get,
};
use std::{collections::BTreeMap, os::unix::fs::PermissionsExt};
use tower::ServiceExt;

async fn command(state: &AppState, name: &str, params: Value) -> (StatusCode, Value) {
    let response = aq_server::build_admin_router(state.clone())
        .oneshot(
            Request::post(format!("/api/v1/commands/{name}"))
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(Body::from(json!({"params":params}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 262144).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn forge(c: &mut Case) -> Arc<AtomicUsize> {
    use aq_delivery::github::{DeliveryConfig, GitHubAppConfig, Installation};
    use rsa::{pkcs1::EncodeRsaPrivateKey, pkcs8::LineEnding};

    let onboarding = json!({"binding_generation":c.id.binding_generation,
        "request":{"github":{"owner":"aq","name":"aq-git"}},"default_branch":"main"});
    sqlx::query("INSERT INTO repository_onboardings(operation_id,actor_id,request_digest,project_id,repository_id,step,state,created_at_ms,updated_at_ms) VALUES($1,$2,repeat('b',64),$3,$4,'bound',$5,$6,$6)")
        .bind(Uuid::new_v4()).bind(c.env.f.actor).bind(c.id.project_id).bind(c.id.repository_id)
        .bind(onboarding).bind(NOW as i64).execute(&c.pool).await.unwrap();

    let pull = c.task_pull(&c.id.head);
    let pr = json!({"number":32,"html_url":pull.pull_request.url,
        "state":"closed","merged":true,"merge_commit_sha":pull.merge_sha,
        "head":{"ref":pull.head_branch,"sha":c.id.head,"repo":{"full_name":"aq/aq-git"}},
        "base":{"ref":"main","sha":pull.pull_request.base_sha,"repo":{"full_name":"aq/aq-git"}}});
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = reads.clone();
    let listed = pr.clone();
    let app = Router::new()
        .route(
            "/app/installations/42/access_tokens",
            post(|| async {
                (
                    StatusCode::CREATED,
                    Json(json!({"token":Uuid::new_v4().to_string(),
                "expires_at":(chrono::Utc::now()+chrono::Duration::hours(1)).to_rfc3339()})),
                )
            }),
        )
        .route(
            "/repos/aq/aq-git/pulls",
            get(move || {
                let listed = listed.clone();
                async move { Json(json!([listed])) }
            }),
        )
        .route(
            "/repos/aq/aq-git/pulls/32",
            get(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                let pr = pr.clone();
                async move { Json(pr) }
            }),
        )
        .route(
            "/repos/aq/aq-git/rules/branches/main",
            get(|| async {
                Json(json!([{"type":"required_status_checks","parameters":{
                "required_status_checks":[{"context":"tests","integration_id":7}]}}]))
            }),
        )
        .route(
            "/repos/aq/aq-git/branches/main",
            get(|| async { Json(json!({"protected":true})) }),
        )
        .fallback(|method: axum::http::Method| async move {
            assert_eq!(
                method,
                axum::http::Method::GET,
                "receipt replay attempted a forge write"
            );
            StatusCode::NOT_FOUND
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let key = c.env._directory.path().join("replay-app.pem");
    let private = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    std::fs::write(
        &key,
        private.to_pkcs1_pem(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();
    Arc::make_mut(&mut c.env.f.state.config).delivery = Some(DeliveryConfig {
        github: Some(GitHubAppConfig {
            app_id: 7,
            private_key_file: key,
            installations: vec![Installation {
                owner: "aq".into(),
                installation_id: 42,
            }],
            api_base: format!("http://{addr}"),
            request_timeout_secs: 3,
        }),
        ..Default::default()
    });
    reads
}

async fn setup() -> (Case, Service, String, Arc<AtomicUsize>) {
    setup_with_dequeue(true).await
}

async fn setup_with_dequeue(dequeued: bool) -> (Case, Service, String, Arc<AtomicUsize>) {
    let (f, _, report) = Box::pin(prepare_with_policy_checks(
        true,
        true,
        None,
        false,
        Some(default_policy("required")),
        true,
    ))
    .await;
    let env = Box::pin(finish_auto_env(
        f,
        report,
        StatusCode::OK,
        ReportSource::Pushed { changed: true },
    ))
    .await;
    let mut c = Box::pin(Case::from_env(env)).await;
    let reads = forge(&mut c).await;

    let path = c.env._directory.path().join("replay-key");
    std::fs::write(&path, [9_u8; 32]).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let keys = Keyring::load(&ProtectionConfig {
        active_key_id: "test".into(),
        keys: vec![KeyFile {
            id: "test".into(),
            file: path,
        }],
    })
    .unwrap();
    let state = &c.env.f.state;
    let namespace = Namespace {
        namespace_id: Uuid::new_v4(),
        generation: 1,
        name: "external-merge-replay".into(),
        workspace_id: c.env.f.selection.lineage.workspace_id,
        project_id: c.id.project_id,
        owner_user_id: c.env.f.actor,
    };
    let graph = Arc::new(GatewayGraph(state.agent_access.clone().unwrap()));
    let mut service = Service::new_host2(
        state,
        namespace,
        Arc::new(keys),
        CatalogProfile::Host10,
        graph,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    service.installation_routing = true;
    service.initialize(c.env.f.actor).await.unwrap();

    if dequeued {
        sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','not_mergeable',$3)")
        .bind(c.id.report_id).bind(c.id.task_id).bind(NOW as i64)
        .execute(&c.pool).await.unwrap();
        use aq_delivery::pull_request_interventions::{self as interventions, Action, Receipt};
        let mut tx = c.pool.begin().await.unwrap();
        interventions::record(
            &mut tx,
            &Receipt {
                operation_id: Uuid::new_v4(),
                action: Action::Dequeue,
                project_id: c.id.project_id,
                repository: "aq/aq-git",
                number: 32,
                reason: "supervisor paused merge queue",
                caller_kind: "supervisor",
                caller_id: c.env.f.actor,
                payload_digest: &"a".repeat(64),
                tasks: &[c.id.task_id],
                response: &json!({"forge":{"state":"removed"}}),
                recorded_at_ms: NOW as i64,
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let mut url = reqwest::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    url.set_path(c.env.f.db.options().get_database().unwrap());
    (c, service, url.to_string(), reads)
}

fn family(
    nested: bool,
) -> (
    aq_playbook_host::model::Artifact,
    Option<aq_playbook_host::model::Artifact>,
) {
    let source = builtin::delivery(false);
    let catalog = request::pinned_catalog(&source).unwrap();
    let mut playbook: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vendor/aq-playbooks-e8b8241f/contracts/aq-host-2.3.0/examples/deliver-by-playbook/draft.json",
    ))).unwrap();
    // Keep the fixture's ordinary publish, open, check, merge and complete
    // sequence. Any refusal should fail this run and leave the claim held.
    let steps = playbook["steps"].as_object_mut().unwrap();
    for name in [
        "passed",
        "may_return",
        "send_back",
        "hold",
        "notify",
        "park",
        "held",
        "returned",
        "ended",
    ] {
        steps.remove(name);
    }
    for step in steps.values_mut() {
        for dest in step["edges"].as_object_mut().unwrap().values_mut() {
            if matches!(dest.as_str(), Some("ended" | "park" | "may_return")) {
                *dest = json!("failed");
            }
        }
        if let Some(command) = step["op"]["command"].as_str() {
            step["edges"] = catalog.commands[command]
                .outcomes
                .keys()
                .map(|outcome| {
                    (
                        outcome.clone(),
                        step["edges"]
                            .get(outcome)
                            .cloned()
                            .unwrap_or(json!("failed")),
                    )
                })
                .collect();
        }
    }
    steps.get_mut("await_checks").unwrap()["op"]["accepted_outcomes"] = json!(["passed"]);
    steps.get_mut("await_checks").unwrap()["edges"]["completed"] = json!("merge");
    let mut record = request::engine_record(&source, "external-merge-replay");
    let seal = |record, value| {
        draft::seal(&draft::Workspace {
            markdown: "Replay the verified merge and settle the original result.".into(),
            record,
            catalog: request::catalog_for(&source, &catalog).unwrap(),
            facts: BTreeMap::new(),
            draft: serde_json::from_value(value).unwrap(),
        })
        .unwrap()
    };
    if !nested {
        return (seal(record, playbook), None);
    }
    let mut leaf = playbook.clone();
    leaf["triggers"] = json!([]);
    let child = seal(draft::child_record(&record, "publish"), leaf);
    record
        .callables
        .insert("publish".into(), draft::callable(&child));
    playbook["entries"]["main"]["start"] = json!("delegate");
    let mut edges = json!({"cancelled":"failed","failed":"failed"});
    for name in playbook["entries"]["main"]["outcomes"]
        .as_object()
        .unwrap()
        .keys()
    {
        edges[name] = json!(if name == "delivered" {
            "delivered"
        } else {
            "failed"
        });
    }
    playbook["steps"] = json!({
        "delegate":{"op":{"kind":"call","dependency":"publish","entry":"main","mode":"wait","bind":"answer","input":{"op":"ref","root":"input","path":[]}},
                    "edges":edges,"on_error":"failed"},
        "delivered":playbook["steps"]["delivered"],"failed":playbook["steps"]["failed"]});
    (seal(record, playbook), Some(child))
}

async fn start_driver(service: Service, url: &str) -> Driver {
    Driver::start(
        service,
        Default::default(),
        super::super::super::super::review_engine_factory(url.into()),
    )
    .await
    .unwrap()
}

fn params(c: &Case, op: Uuid) -> Value {
    json!({"project_id":c.id.project_id,"report_id":c.id.report_id,"revision":c.id.revision,
        "repository_id":c.id.repository_id,"operation_id":op,"attempt_id":c.id.attempt_id,
        "assignment_generation":c.env.report.binding.assignment_generation,"pull_request":32})
}

async fn activate(c: &Case, driver: &Driver, nested: bool) {
    let (artifact, child) = family(nested);
    if cfg!(feature = "scoped_playbooks") {
        // Use the actual driver reconciliation on the first quantum and
        // after restart. A legacy binding cannot receive project events.
        sqlx::query("INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,commands,events,capabilities,facts,markdown,revision,updated_at_ms)
                     VALUES('replay','registered','aq.delivery','project','Replay an exact merge','coding','[]','[]','[]','[]','Replay the verified merge and settle the original result.',1,1)")
            .execute(&c.pool).await.unwrap();
        sqlx::query("INSERT INTO playbook_authoring_runs(source_id,source_revision,source_digest,facts_digest,record_digest,status,active,artifact_digest,artifact,created_at_ms,finished_at_ms)
                     VALUES('replay',1,$1,$1,$1,'saved',true,$2,$3,1,2)")
            .bind(&artifact.content.source.digest).bind(&artifact.digest).bind(json!(artifact))
            .execute(&c.pool).await.unwrap();
        if let Some(child) = child {
            sqlx::query("INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,commands,events,capabilities,facts,revision,updated_at_ms,parent_source_id,child_name)
                VALUES('replay.publish','registered','aq.delivery.publish','project','Deliver a result','coding','[]','[]','[]','[]',1,1,'replay','publish')")
                .execute(&c.pool).await.unwrap();
            sqlx::query("INSERT INTO playbook_authoring_runs(source_id,source_revision,source_digest,facts_digest,record_digest,status,active,artifact_digest,artifact,created_at_ms,finished_at_ms,parent_run_id)
                SELECT 'replay.publish',1,$1,$1,$1,'saved',true,$2,$3,1,2,id FROM playbook_authoring_runs WHERE source_id='replay' AND active")
                .bind(&child.content.source.digest).bind(&child.digest).bind(json!(child)).execute(&c.pool).await.unwrap();
        }
        sqlx::query(
            "INSERT INTO scoped_playbook_settings(key,value) VALUES($1,to_jsonb('replay'::text))",
        )
        .bind(format!("project.{}.playbooks.delivery", c.id.project_id))
        .execute(&c.pool)
        .await
        .unwrap();
        return;
    }
    let service = &driver.service;
    let namespace = &service.namespace;
    let grant = Uuid::new_v4();
    service
        .grant(
            c.env.f.actor,
            grant,
            GrantScope {
                workspace_id: namespace.workspace_id,
                project_id: namespace.project_id,
                recipients: vec![],
                capabilities: HOST10_CAPABILITIES
                    .iter()
                    .chain(&HOST10_DELIVERY_CAPABILITIES)
                    .map(|name| name.to_string())
                    .collect(),
            },
            NOW as i64 + 86_400_000,
        )
        .await
        .unwrap();

    driver.install(artifact.clone()).await.unwrap();
    driver
        .activate("aq.delivery".into(), artifact.digest, grant, 1)
        .await
        .unwrap();
}

async fn report(c: &Case, params: Value) -> Value {
    let (status, answer) = command(&c.env.f.state, "result.delivery.merged", params).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    answer
}

async fn events(c: &Case) -> Vec<(Uuid, Value)> {
    sqlx::query_as(
        "SELECT event_id,engine_receipt FROM playbook_outbox
        WHERE producer='aq.host.bridge@1' AND engine_receipt#>>'{result_ready,result_id}'=$1",
    )
    .bind(c.id.report_id.to_string())
    .fetch_all(&c.pool)
    .await
    .unwrap()
}

async fn drive_delivery(c: &Case, driver: &Driver) {
    for _ in 0..32 {
        driver.quantum().await.unwrap();
        if !c.env.holds_task().await {
            break;
        }
    }
    assert!(
        !c.env.holds_task().await,
        "the original claim is released by work.complete"
    );
    let ended: String =
        sqlx::query_scalar("SELECT decision FROM delivery_decisions WHERE result_id=$1")
            .bind(c.id.report_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(ended, "completed");
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    check_graph_completion(&c.env);
    let operations: Vec<(String, String, Value)> = sqlx::query_as(
        "SELECT command_name,status,request FROM playbook_host_operations
         WHERE request#>>'{result_ready,result_id}'=$1 AND request?'external_merge_replay'
         ORDER BY command_name",
    )
    .bind(c.id.report_id.to_string())
    .fetch_all(&c.pool)
    .await
    .unwrap();
    assert_eq!(operations.len(), 4, "{operations:?}");
    for ((command, status, request), (want_command, want_status)) in operations.iter().zip([
        ("branch.publish", "published"),
        ("pull_request.await_checks", "passed"),
        ("pull_request.merge", "merged"),
        ("pull_request.open", "opened"),
    ]) {
        assert_eq!(
            (command.as_str(), status.as_str()),
            (want_command, want_status)
        );
        let origin = &request["result_ready"];
        assert_eq!(origin["project_id"], json!(c.id.project_id));
        assert_eq!(origin["task_id"], json!(c.id.task_id));
        assert_eq!(origin["attempt_id"], json!(c.id.attempt_id));
        assert_eq!(origin["result_id"], json!(c.id.report_id));
        assert!(
            request["delivery_admission_started"].is_null(),
            "replay crossed a forge write boundary"
        );
    }
    let mut tx = c.pool.begin().await.unwrap();
    assert!(
        aq_delivery::pull_request_interventions::enqueue_blocked(
            &mut tx,
            c.id.project_id,
            32,
            c.id.task_id,
            Some(&c.id.head),
        )
        .await
        .unwrap(),
        "the audited dequeue still fences an actual enqueue"
    );
}

#[tokio::test]
async fn a_verified_exact_merge_reannounces_the_dequeued_result() {
    Box::pin(verified_replay(false)).await;
}

#[cfg(feature = "scoped_playbooks")]
#[tokio::test]
async fn replay_in_a_delivery_child_keeps_the_verified_root_and_never_enqueues() {
    Box::pin(verified_replay(true)).await;
}

#[cfg(feature = "scoped_playbooks")]
#[tokio::test]
async fn a_finished_child_that_lost_the_replay_marker_is_repaired_only_once() {
    let (c, service, url, reads) = Box::pin(setup()).await;
    let driver = start_driver(service.clone(), &url).await;
    activate(&c, &driver, true).await;
    let operation = Uuid::new_v4();
    let input = params(&c, operation);
    let first = report(&c, input.clone()).await;
    // Model the old server. Its child kept the task identity while losing the
    // scheduled replay marker between the parent's event and the frozen intent.
    sqlx::raw_sql(
        "CREATE FUNCTION lose_origin_once() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
        IF NEW.command_name='pull_request.merge' AND NOT EXISTS (
            SELECT FROM playbook_host_operations WHERE command_name='pull_request.merge')
        THEN NEW.request=NEW.request-'external_merge_replay'; END IF;
        RETURN NEW; END $$;
        CREATE TRIGGER lose_origin BEFORE INSERT ON playbook_host_operations
        FOR EACH ROW EXECUTE FUNCTION lose_origin_once();",
    )
    .execute(&c.pool)
    .await
    .unwrap();
    for _ in 0..32 {
        driver.quantum().await.unwrap();
        let lost:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM playbook_host_operations WHERE command_name='pull_request.merge' AND status='not_mergeable')").fetch_one(&c.pool).await.unwrap();
        if lost {
            break;
        }
    }
    let prior = events(&c).await;
    assert_eq!(prior.len(), 1);
    assert!(c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 0);
    driver.stop().await.unwrap();
    let driver = start_driver(service, &url).await;
    driver.recover().await.unwrap();
    // Recovery never issues a real merge. Only the missing child reply
    // is repaired, then the ordinary work.complete path releases the claim.
    for _ in 0..40 {
        driver.quantum().await.unwrap();
        if !c.env.holds_task().await {
            break;
        }
    }
    for _ in 0..3 {
        driver.quantum().await.unwrap();
    }
    let after = events(&c).await;
    if after.len() != 2 {
        let rows: Vec<Value>=sqlx::query_scalar("SELECT jsonb_build_array(
            o.command_name,o.status,o.request->>'answer_note',o.request->>'external_merge_replay',
            o.request->>'expected_head_sha',o.request->>'pull_request',e.run_id,o.operation_id=e.operation_id,
            playbook_run_finished(o.namespace_id,o.generation,e.run_id),
            o.created_at_ms, o.completed_at_ms, t.emitted_at_ms, d.decided_at_ms, d.reason, q.queued_at_ms,
            o.request ?| array['queue_enqueue','delivery_admission_started'])
            FROM playbook_host_operations o JOIN playbook_effects e USING(namespace_id,generation,intent_id)
            CROSS JOIN delivery_tasks t CROSS JOIN delivery_decisions d CROSS JOIN delivery_external_merge_replays q
            ORDER BY o.created_at_ms").fetch_all(&c.pool).await.unwrap();
        panic!("unexpected replay count: {after:?}, commands: {rows:?}");
    }
    let old = after.iter().find(|(id, _)| *id == prior[0].0).unwrap();
    let new = after.iter().find(|(id, _)| *id != prior[0].0).unwrap();
    assert_eq!(old.1["recovered_by"], json!(new.0));
    assert_eq!(old.1["recovered_external_merge"], json!(operation));
    assert_eq!(report(&c, input).await["receipt"], first["receipt"]);
    assert!(!c.env.holds_task().await);
    assert_eq!(c.evidence().await, 1);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    let commands:Vec<String>=sqlx::query_scalar("SELECT status FROM playbook_host_operations WHERE command_name='pull_request.merge' ORDER BY status").fetch_all(&c.pool).await.unwrap();
    assert_eq!(commands, ["merged", "not_mergeable"]);
    driver.stop().await.unwrap();
}

async fn verified_replay(nested: bool) {
    let (c, service, url, reads) = Box::pin(setup()).await;
    let driver = start_driver(service.clone(), &url).await;
    activate(&c, &driver, nested).await;

    let operation = Uuid::new_v4();
    let input = params(&c, operation);
    let receipt = report(&c, input.clone()).await;
    assert_eq!(receipt["receipt"]["kind"], "aq.external-merge.v1");
    assert_eq!(receipt["receipt"]["identity"], json!(c.id));
    assert_eq!(receipt["receipt"]["merged"]["fit"], "exact");
    assert_eq!(
        receipt["receipt"]["merged"]["required_checks"],
        json!(["tests"])
    );
    assert_eq!(receipt["replay"]["state"], "queued");
    assert_eq!(c.evidence().await, 1);
    assert!(c.env.holds_task().await);

    let (same, fresh) = tokio::join!(
        report(&c, input.clone()),
        report(&c, params(&c, Uuid::new_v4()))
    );
    assert_eq!(same, receipt);
    assert_eq!(fresh["replayed_from"], json!(operation));
    assert_eq!(fresh["receipt"], receipt["receipt"]);

    #[cfg(feature = "scoped_playbooks")]
    {
        use aq_playbook_authoring::scoped_activations::binding;
        // A listener on another project cannot consume this receipt. The
        // host reconciler can still settle verified delivery without a binding.
        let other = Uuid::new_v4();
        sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
                     VALUES($1,1,$2,1,'{}')")
            .bind(other).bind(json!({"graph_workspace_id":Uuid::new_v4()}))
            .execute(&c.pool).await.unwrap();
        let key = format!("project.{}.playbooks.delivery", c.id.project_id);
        sqlx::query("UPDATE scoped_playbook_settings SET key=$2 WHERE key=$1")
            .bind(&key)
            .bind(format!("project.{other}.playbooks.delivery"))
            .execute(&c.pool)
            .await
            .unwrap();
        driver.quantum().await.unwrap();
        driver
            .inspect_binding(binding(other, "aq.delivery"))
            .await
            .unwrap();
        assert!(
            driver
                .inspect_binding(binding(c.id.project_id, "aq.delivery"))
                .await
                .is_err()
        );
        assert_eq!(
            report(&c, input.clone()).await["replay"]["state"],
            "completed"
        );
        assert!(!c.env.holds_task().await);
        assert!(events(&c).await.is_empty());
        sqlx::query(
            "INSERT INTO scoped_playbook_settings(key,value) VALUES($1,to_jsonb('replay'::text))",
        )
        .bind(key)
        .execute(&c.pool)
        .await
        .unwrap();
    }
    // A queued replay fans out once. Delivery settled without a binding must
    // not create a run when that binding returns or the engine restarts.
    driver.quantum().await.unwrap();
    let announced = events(&c).await;
    if cfg!(feature = "scoped_playbooks") {
        assert!(
            announced.is_empty(),
            "completed delivery needs no replay binding"
        );
        assert_eq!(
            report(&c, input.clone()).await["replay"],
            json!({"state":"completed","event_id":null})
        );
        assert!(!c.env.holds_task().await);
    } else {
        assert_eq!(
            announced.len(),
            1,
            "the queued receipt re-announces the original result"
        );
        assert_eq!(announced[0].1["runs"].as_array().unwrap().len(), 1);
        assert_eq!(
            report(&c, input.clone()).await["replay"],
            json!({"state":"announced","event_id":announced[0].0})
        );
        assert!(c.env.holds_task().await);
    }
    driver.stop().await.unwrap();
    let driver = start_driver(service, &url).await;
    driver.recover().await.unwrap();
    if announced.is_empty() {
        assert!(!c.env.holds_task().await);
        check_graph_completion(&c.env);
        let commands: i64 = sqlx::query_scalar("SELECT count(*) FROM playbook_host_operations WHERE request#>>'{result_ready,result_id}'=$1")
            .bind(c.id.report_id.to_string()).fetch_one(&c.pool).await.unwrap();
        assert_eq!(
            commands, 0,
            "native settlement must not dispatch a delivery run"
        );
    } else {
        drive_delivery(&c, &driver).await;
    }

    let finished = report(&c, input).await;
    assert_eq!(finished["receipt"], receipt["receipt"]);
    assert_eq!(
        finished["replay"],
        json!({"state":"completed","event_id":announced.first().map(|(id, _)| *id)})
    );
    for _ in 0..3 {
        driver.quantum().await.unwrap();
    }
    assert_eq!(events(&c).await, announced);
    assert_eq!(c.evidence().await, 1);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        reads.load(Ordering::SeqCst),
        2,
        "the repeated requests and Delivery use the receipt"
    );
    driver.stop().await.unwrap();
}

#[tokio::test]
async fn replaying_a_legacy_receipt_repairs_only_its_original_result_and_preserves_owner_holds() {
    let (c, service, url, reads) = Box::pin(setup()).await;
    let operation = Uuid::new_v4();
    let Verdict::Merged(verified) = c.verify(&c.id.head, &NoLineage).await else {
        panic!("fixture must provide an exact protected merge");
    };
    let hold_id = Uuid::new_v4();
    let (status, saved) = command(&c.env.f.state, "task.delivery.hold", json!({
        "project_id":c.id.project_id,"task_id":c.id.task_id,"operation_id":hold_id,"mode":"publish",
        "reason":"Independent owner approval","release_condition":"Owner confirms acceptance",
    })).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let legacy = c.record(operation, &verified).await.unwrap();
    let source: Value =
        sqlx::query_scalar("SELECT to_jsonb(s) FROM source_transfers s WHERE attempt_id=$1")
            .bind(c.id.attempt_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    let driver = start_driver(service, &url).await;
    activate(&c, &driver, false).await;
    driver.quantum().await.unwrap();
    assert!(
        events(&c).await.is_empty(),
        "the pre-upgrade receipt has no replay"
    );
    assert!(c.env.holds_task().await);

    let original = params(&c, operation);
    for (field, value) in [
        ("attempt_id", json!(Uuid::new_v4())),
        (
            "assignment_generation",
            json!(c.env.report.binding.assignment_generation + 1),
        ),
        ("revision", json!("1".repeat(64))),
        ("project_id", json!(Uuid::new_v4())),
    ] {
        let mut wrong = original.clone();
        wrong[field] = value;
        let (status, answer) = command(&c.env.f.state, "result.delivery.merged", wrong).await;
        assert!(status.is_client_error(), "{field}: {answer}");
    }
    let no_replay: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT 1 FROM delivery_external_merge_replays WHERE operation_id=$1)",
    )
    .bind(operation)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert!(no_replay);

    let decision_id = pending_review(&c).await;
    let waiting = report(&c, original.clone()).await;
    assert_eq!(waiting["receipt"], legacy);
    assert_eq!(waiting["replay"]["state"], "held");
    driver.quantum().await.unwrap();
    assert!(
        events(&c).await.is_empty(),
        "an outstanding owner decision gates re-announcement"
    );
    sqlx::query("UPDATE human_decision_requests SET state='cancelled',decision_revision=2 WHERE decision_id=$1")
        .bind(decision_id).execute(&c.pool).await.unwrap();

    let repaired = report(&c, original.clone()).await;
    assert_eq!(repaired["receipt"], legacy);
    assert_eq!(repaired["replay"]["state"], "queued");
    for _ in 0..4 {
        driver.quantum().await.unwrap();
    }
    assert_eq!(events(&c).await.len(), 1);
    assert!(c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 0);
    let status: String = sqlx::query_scalar(
        "SELECT status FROM playbook_host_operations WHERE command_name='branch.publish'",
    )
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(status, "running", "owner hold still gates replay");
    assert_eq!(
        sqlx::query_scalar::<_, Value>(
            "SELECT to_jsonb(s) FROM source_transfers s WHERE attempt_id=$1"
        )
        .bind(c.id.attempt_id)
        .fetch_one(&c.pool)
        .await
        .unwrap(),
        source
    );
    let (status, released) = command(&c.env.f.state, "task.delivery.release", json!({
        "project_id":c.id.project_id,"task_id":c.id.task_id,"operation_id":Uuid::new_v4(),
        "hold_id":hold_id,"result_id":c.id.report_id,"evidence":"Owner verified the original result",
    })).await;
    assert_eq!(status, StatusCode::OK, "{released}");
    c.env.f.time.fetch_add(30_000, Ordering::SeqCst);
    drive_delivery(&c, &driver).await;
    assert_eq!(report(&c, original).await["receipt"], legacy);
    assert_eq!(events(&c).await.len(), 1);
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "the repair reused the immutable receipt"
    );
    driver.stop().await.unwrap();
}

#[cfg(feature = "scoped_playbooks")]
#[tokio::test]
async fn approved_queue_release_can_finish_an_already_waiting_child_with_a_lost_marker() {
    let (c, service, url, _) = Box::pin(setup_with_dequeue(false)).await;
    let driver = start_driver(service.clone(), &url).await;
    activate(&c, &driver, true).await;
    let hold = Uuid::new_v4();
    let (status, saved) = command(
        &c.env.f.state,
        "task.delivery.hold",
        json!({
            "operation_id":hold,"project_id":c.id.project_id,"task_id":c.id.task_id,
            "mode":"queue","reason":"review merge","release_condition":"approve exact head"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let operation = Uuid::new_v4();
    let input = params(&c, operation);
    let receipt = report(&c, input.clone()).await;
    assert_eq!(receipt["replay"]["state"], "held", "{receipt}");
    // The queue gate in the incident was opened on the published PR
    // before it merged. Our fixture starts with an already closed PR.
    sqlx::query("UPDATE delivery_admission_holds SET activation=$1 WHERE hold_id=$2")
        .bind(json!({"result_id":c.id.report_id,"pull_request":32,"published_head":c.id.head}))
        .bind(hold)
        .execute(&c.pool)
        .await
        .unwrap();
    let (status, released) = command(
        &c.env.f.state,
        "task.delivery.release",
        json!({
            "operation_id":Uuid::new_v4(),"project_id":c.id.project_id,"task_id":c.id.task_id,
            "hold_id":hold,"result_id":c.id.report_id,"pull_request":32,
            "published_head":c.id.head,"evidence":"Reviewed exact merge"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{released}");
    sqlx::raw_sql(
        "CREATE FUNCTION lose_waiting_origin() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
        IF NEW.command_name='pull_request.merge'
        THEN NEW.request=NEW.request-'external_merge_replay'; END IF;
        RETURN NEW; END $$;
        CREATE TRIGGER lose_origin BEFORE INSERT ON playbook_host_operations
        FOR EACH ROW EXECUTE FUNCTION lose_waiting_origin();",
    )
    .execute(&c.pool)
    .await
    .unwrap();
    let mut waiting = None;
    for _ in 0..32 {
        driver.quantum().await.unwrap();
        waiting=sqlx::query_scalar::<_,Uuid>("SELECT operation_id FROM playbook_host_operations WHERE command_name='pull_request.merge' AND status='running' AND request->>'delivery_admission_waited'='true' AND NOT request?'external_merge_replay'").fetch_optional(&c.pool).await.unwrap();
        if waiting.is_some() {
            break;
        }
    }
    let waiting = waiting.expect("legacy child waits for the released queue hold");
    let before = events(&c).await;
    assert_eq!(before.len(), 1);
    assert!(c.env.holds_task().await);
    driver.stop().await.unwrap();
    let driver = start_driver(service, &url).await;
    driver.recover().await.unwrap();
    let decision_id = pending_review(&c).await;
    due_again(&c, waiting).await;
    driver.quantum().await.unwrap();
    let still_waiting:bool=sqlx::query_scalar("SELECT status='running' AND observed_at_ms IS NOT NULL FROM playbook_host_operations WHERE operation_id=$1").bind(waiting).fetch_one(&c.pool).await.unwrap();
    assert!(still_waiting, "pending owner decision must prevent replay");
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 0);
    sqlx::query("UPDATE human_decision_requests SET state='cancelled',decision_revision=2 WHERE decision_id=$1")
        .bind(decision_id).execute(&c.pool).await.unwrap();

    due_again(&c, waiting).await;
    for _ in 0..32 {
        driver.quantum().await.unwrap();
        if !c.env.holds_task().await {
            break;
        }
    }
    let result:Vec<(Uuid,String,bool)>=sqlx::query_as("SELECT operation_id,status, request ?| array['queue_enqueue','delivery_admission_started'] FROM playbook_host_operations WHERE command_name='pull_request.merge'").fetch_all(&c.pool).await.unwrap();
    assert_eq!(result, vec![(waiting, "merged".into(), false)]);
    assert_eq!(events(&c).await, before);
    assert_eq!(report(&c, input).await["receipt"], receipt["receipt"]);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    assert!(!c.env.holds_task().await);
    driver.stop().await.unwrap();
}

async fn pending_review(c: &Case) -> Uuid {
    let subject = "d".repeat(64);
    let decision_id = Uuid::new_v4();
    sqlx::query("INSERT INTO review_subjects(subject_digest,report_id,project_id,workspace_id,task_id,sealed_version,key_id,nonce,ciphertext)
                 VALUES($1,$2,$3,$4,$5,1,'fixture',decode(repeat('00',12),'hex'),decode(repeat('00',16),'hex'))")
        .bind(&subject).bind(c.id.report_id).bind(c.id.project_id).bind(c.env.f.selection.lineage.workspace_id).bind(c.id.task_id)
        .execute(&c.pool).await.unwrap();
    sqlx::query("INSERT INTO human_decision_requests(decision_id,requester_id,operation_id,request_digest,subject_digest,decision_revision,state,expires_at_ms,sealed_version,key_id,nonce,ciphertext)
                 VALUES($1,$2,$3,repeat('a',64),$4,1,'pending',$5,1,'fixture',decode(repeat('00',12),'hex'),decode(repeat('00',16),'hex'))")
        .bind(decision_id).bind(c.env.f.actor).bind(Uuid::new_v4()).bind(subject).bind(NOW as i64 + 60_000)
        .execute(&c.pool).await.unwrap();
    decision_id
}

// The fixture clock is fixed. Make the same operation due at the next poll.
#[cfg(feature = "scoped_playbooks")]
async fn due_again(c: &Case, operation: Uuid) {
    sqlx::query("UPDATE playbook_host_operations SET observed_at_ms=NULL WHERE operation_id=$1")
        .bind(operation)
        .execute(&c.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn verified_merge_replay_releases_a_historical_checks_conflict_once() {
    let (c, service, url, reads) = Box::pin(setup()).await;
    let id = &c.id;
    let conflict = Uuid::new_v4();
    let request = json!({"pull_request":32,"result_head":id.head,"check_target":c.target,
        "result_ready":{"task_id":id.task_id,"project_id":id.project_id,
            "attempt_id":id.attempt_id,"result_id":id.report_id}});
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,
                    command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms)
                 VALUES($1,$2,1,'old-checks','pull_request.await_checks',$3,0,$4,'conflict','{}',$5,$6)")
        .bind(conflict).bind(service.namespace.namespace_id).bind(id.task_id.to_string())
        .bind(request).bind(NOW as i64 - 2).bind(NOW as i64 - 1).execute(&c.pool).await.unwrap();
    sqlx::query("UPDATE delivery_decisions SET reason='policy',detail='PR head changed during required checks' WHERE result_id=$1")
        .bind(id.report_id).execute(&c.pool).await.unwrap();
    let hold = Uuid::new_v4();
    sqlx::query("INSERT INTO task_holds(comment_id,project_id,task_id,attempt_id,attempts,reason,comment_body,held_at)
                 VALUES($1,$2,$3,$4,1,'delivery_policy_held','PR head changed',to_timestamp(1))")
        .bind(hold).bind(id.project_id).bind(id.task_id).bind(id.attempt_id).execute(&c.pool).await.unwrap();
    assert!(c.env.holds_task().await);
    assert!(events(&c).await.is_empty());

    let updated = "b".repeat(40);
    let main = c.task_pull(&updated).merge_sha.unwrap();
    let history = Scratch::new();
    history.commit("base", &[("file", "before\n")]);
    history.commit(&id.head, &[("file", "retained change\n")]);
    history.commit(&updated, &[("other", "new from main\n")]);
    history.commit(&main, &[]);
    let Verdict::Merged(merged) = c.verify_at(&updated, &main, &history).await else {
        panic!("protected main contains the retained change at the updated PR head")
    };
    assert_eq!(merged.fit, Fit::Updated);
    assert_eq!(merged.required_checks, ["tests"]);
    // Reuse the receipt recorded while the task was held, as on upgrade.
    let op = Uuid::new_v4();
    let receipt = c.record(op, &merged).await.unwrap();
    let checks: (String, String) = sqlx::query_as(
        "SELECT checks_state,checks_head FROM delivery_pull_requests WHERE task_id=$1 AND number=32",
    )
    .bind(id.task_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(checks, ("passed".into(), updated));
    let driver = start_driver(service, &url).await;
    activate(&c, &driver, false).await;
    let input = params(&c, op);
    let replay = report(&c, input.clone()).await;
    assert_eq!(replay["receipt"], receipt);
    assert_eq!(replay["replay"]["state"], "queued", "{replay}");

    drive_delivery(&c, &driver).await;
    let announced = events(&c).await;
    assert_eq!(announced.len(), 1);
    let completed = report(&c, input.clone()).await;
    assert_eq!(
        completed["replay"],
        json!({"state":"completed","event_id":announced[0].0})
    );
    assert_eq!(report(&c, input).await, completed);
    assert_eq!(
        report(&c, params(&c, Uuid::new_v4())).await["receipt"],
        receipt
    );
    assert_eq!(c.evidence().await, 1);
    assert_eq!(events(&c).await, announced);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(reads.load(Ordering::SeqCst), 0);

    let (original, task_hold, merge): (Value, Value, Value) = sqlx::query_as(
        "SELECT original_hold,original_task_hold,merge_evidence
         FROM delivery_merge_resolutions WHERE result_id=$1",
    )
    .bind(id.report_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(original["reason"], "policy");
    assert_eq!(original["detail"], "PR head changed during required checks");
    assert_eq!(task_hold["comment_id"], json!(hold));
    assert_eq!(merge["operation_id"], json!(op));
    assert_eq!(merge["merge_sha"], main);
    let (cleared, status): (bool, String) = sqlx::query_as(
        "SELECT h.cleared_at IS NOT NULL,o.status FROM task_holds h,playbook_host_operations o
         WHERE h.comment_id=$1 AND o.operation_id=$2",
    )
    .bind(hold)
    .bind(conflict)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert!(cleared);
    assert_eq!(status, "conflict");
    driver.stop().await.unwrap();
}

#[tokio::test]
async fn verified_merge_report_completes_a_policy_held_result_without_a_playbook_run() {
    let (c, _service, _url, reads) = Box::pin(setup()).await;
    sqlx::query("UPDATE delivery_decisions SET reason='policy',detail='stale pre-merge conflict' WHERE result_id=$1")
        .bind(c.id.report_id).execute(&c.pool).await.unwrap();
    let input = params(&c, Uuid::new_v4());
    let receipt = report(&c, input.clone()).await;
    assert_eq!(receipt["replay"]["state"], "completed", "{receipt}");
    assert!(!c.env.holds_task().await);
    assert!(events(&c).await.is_empty());
    assert_eq!(report(&c, input).await, receipt);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    let original: Value = sqlx::query_scalar(
        "SELECT original_hold FROM delivery_merge_resolutions WHERE result_id=$1",
    )
    .bind(c.id.report_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(original["reason"], "policy");
    assert_eq!(original["detail"], "stale pre-merge conflict");
}

#[path = "exhausted_budget.rs"]
mod exhausted_budget;
