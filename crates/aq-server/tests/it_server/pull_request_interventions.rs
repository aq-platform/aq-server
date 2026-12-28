//! `pull_request.close` and `pull_request.dequeue` (task a7c4e2d1): the owner
//! and the global supervisor close or dequeue a pull request of a project's
//! onboarded repository through AQ's GitHub App, with a reason; a project
//! supervisor is refused. A pull request that backs an AQ publication is
//! settled by the delivery driver. The calls are audited and keep the App
//! token private.
use crate::common::supervisor::supervisor_token;
use aq_playbook_domain::{
    Namespace,
    delivery_runs::DeliveryRuns,
    delivery_store::{DeliveryPort, PgDelivery},
    host_operations::Operations,
    host_values::HostResult,
};
use aq_server::{
    AppState, config::Config, identity::verifier_from_config, project_bindings::domain,
    test_support::TestDb,
};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    routing::{patch, post},
};
use chrono::{TimeZone, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const NOW: i64 = 1_000_000;
/// Closed and dequeued by the App.
const BACKING: u64 = 615;
/// The forge refuses the App, as it refused the proxy profile on 2026-12-09.
const FORBIDDEN: u64 = 616;

#[derive(Default)]
struct Forge {
    token: String,
    /// `METHOD path` of each call other than the token mint.
    calls: Vec<String>,
    graphql: Vec<Value>,
    queue_head: Option<String>,
    queue_state: Option<&'static str>,
    queue_draft: bool,
    null_queue_head: bool,
    unavailable_pull: bool,
    lose_enqueue_response: bool,
    permission_at: Option<&'static str>,
    permission_http: bool,
}
type Shared = Arc<Mutex<Forge>>;

fn pull(number: u64, state: &str) -> Value {
    json!({"number": number, "html_url": format!("https://github.com/aq/fixture/pull/{number}"),
        "state": state, "merged": false, "merged_at": null, "mergeable": true,
        "mergeable_state": "clean", "head": {"ref": "aq/task", "sha": "a".repeat(40)},
        "base": {"ref": "main", "sha": "c".repeat(40)}})
}

async fn forge() -> (Shared, String) {
    let shared: Shared = Arc::new(Mutex::new(Forge {
        token: format!("{}{}0000", ["gh", "s_"].concat(), Uuid::new_v4().simple()),
        queue_head: Some("a".repeat(40)),
        ..Default::default()
    }));
    let mint = |State(f): State<Shared>| async move {
        let token = f.lock().unwrap().token.clone();
        (
            StatusCode::CREATED,
            Json(json!({"token": token,
                "expires_at": (Utc::now() + chrono::Duration::hours(1)).to_rfc3339()})),
        )
    };
    let close = |State(f): State<Shared>, axum::extract::Path(number): axum::extract::Path<u64>| async move {
        let mut f = f.lock().unwrap();
        f.calls.push(format!("PATCH {number}"));
        if number == FORBIDDEN {
            return (
                StatusCode::FORBIDDEN,
                Json(
                    json!({"message": format!("Resource not accessible by integration: {}", f.token)}),
                ),
            );
        }
        (StatusCode::OK, Json(pull(number, "closed")))
    };
    let read = |State(f): State<Shared>, axum::extract::Path(number): axum::extract::Path<u64>| async move {
        let mut f = f.lock().unwrap();
        f.calls.push(format!("GET {number}"));
        if f.unavailable_pull {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"message": "read unavailable"})),
            );
        }
        let mut answer = pull(number, "open");
        answer["draft"] = json!(false);
        (StatusCode::OK, Json(answer))
    };
    let graphql = |State(f): State<Shared>, Json(body): Json<Value>| async move {
        let mut f = f.lock().unwrap();
        f.calls.push("POST graphql".into());
        f.graphql.push(body.clone());
        let query = body["query"].as_str().unwrap_or_default();
        if f.permission_at.is_some_and(|at| query.contains(at)) {
            return (
                if f.permission_http {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::OK
                },
                Json(if f.permission_http {
                    json!({"message": "Resource not accessible by integration"})
                } else {
                    json!({"data": null, "errors": [{"type": "FORBIDDEN",
                        "message": "Resource not accessible by integration"}]})
                }),
            );
        }
        (
            StatusCode::OK,
            Json(if query.contains("dequeuePullRequest") {
                assert!(f.queue_head.take().is_some());
                json!({"data": {"dequeuePullRequest": {"mergeQueueEntry": {"state": "QUEUED"}}}})
            } else if query.contains("enqueuePullRequest") {
                assert!(query.contains("expectedHeadOid:$head"));
                assert_eq!(
                    body["variables"],
                    json!({"id": "PR_615", "head": "a".repeat(40)})
                );
                assert!(f.queue_head.replace("a".repeat(40)).is_none());
                if f.lose_enqueue_response {
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({"message": "enqueue response lost"})),
                    );
                }
                json!({"data": {"enqueuePullRequest": {"mergeQueueEntry": {
                    "headCommit": if f.null_queue_head { Value::Null } else { json!({"oid": f.queue_head}) }
                }}}})
            } else {
                json!({"data": {"repository": {"pullRequest": {"id": "PR_615", "merged": false,
                    "state": f.queue_state.unwrap_or("OPEN"), "headRefOid": "a".repeat(40), "isDraft": f.queue_draft, "isMergeQueueEnabled": true,
                    "baseRefName":"main", "baseRef":{"name":"main","prefix":"refs/heads/",
                        "repository":{"nameWithOwner":"aq/fixture"},"target":{"oid":"c".repeat(40)}},
                    "timelineItems": {"nodes": []},
                    "mergeQueueEntry": f.queue_head.as_ref().map(|head| json!({"headCommit": if f.null_queue_head { Value::Null } else { json!({"oid": head}) }}))
                }}}})
            }),
        )
    };
    let app = Router::new()
        .route("/app/installations/42/access_tokens", post(mint))
        .route("/repos/aq/fixture/pulls/{number}", patch(close).get(read))
        .route(
            "/repos/aq/fixture/contents/crates/aq-server/migrations",
            axum::routing::get(|| async { Json(json!([])) }),
        )
        .route("/graphql", post(graphql))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (shared, base)
}

struct Fixture {
    _db: TestDb,
    _dir: tempfile::TempDir,
    state: AppState,
    pool: PgPool,
    admin: Router,
    machine: Router,
    forge: Shared,
    project: Uuid,
    repository: Uuid,
    task: Uuid,
    report: Uuid,
    namespace: Namespace,
    /// The task's running pull request waits.
    waits: [Uuid; 2],
}

impl Fixture {
    async fn new() -> Self {
        let db = TestDb::create().await;
        let store = db.store().await;
        let pool = db.pool().await;
        let now = Utc.timestamp_millis_opt(NOW).unwrap();
        let owner = store
            .bootstrap_owner("owner@localhost", "dev", "owner@localhost", now)
            .await
            .unwrap()
            .unwrap()
            .id;
        let mut config: Config = toml::from_str(
            r#"
format_version=1
environment="development"
[server]
admin_bind="127.0.0.1:0"
worker_bind="127.0.0.1:0"
public_origin="http://127.0.0.1:8080"
[auth]
mode="dev"
dev_email="owner@localhost"
[bootstrap]
owner_email="owner@localhost"
enabled=true
"#,
        )
        .unwrap();
        let (forge, base) = forge().await;
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("app.pem");
        let generated = std::process::Command::new("openssl")
            .args([
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
                "-out",
            ])
            .arg(&key)
            .output()
            .unwrap();
        assert!(generated.status.success());
        config.delivery = Some(aq_delivery::github::DeliveryConfig {
            github: Some(aq_delivery::github::GitHubAppConfig {
                app_id: 8,
                private_key_file: key,
                installations: vec![aq_delivery::github::Installation {
                    owner: "aq".into(),
                    installation_id: 42,
                }],
                api_base: base,
                request_timeout_secs: 5,
            }),
            ..Default::default()
        });
        let state = AppState {
            internal_work: Default::default(),
            identity: verifier_from_config(&config.auth, reqwest::Client::new()),
            config: Arc::new(config),
            store,
            clock: Arc::new(move || now),
            agent_access: None,
            source_retention: None,
        };
        let admin = aq_server::build_admin_router(state.clone());
        let machine = aq_server::build_worker_router_with_owner_app(state.clone(), admin.clone());
        let (project, repository, task) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let binding = json!({
            "schema_version": 1, "project_id": project, "name": "Intervention project",
            "enabled": true, "repository_id": repository, "repository_binding_generation": 1,
            "repository_adapter_reference": "aq.git.configured",
            "graph_adapter_reference": "aq.graph.configured", "graph_workspace_id": Uuid::new_v4(),
            "allowed_node_ids": [], "allowed_worker_groups": [], "allowed_environments": [],
            "policy": {"identity":"policy", "revision":"1", "digest":"b".repeat(64)}, "context": [],
            "ceilings": {"permissions":[],"context_bytes":8192,"wall_time_ms":60000,
                "memory_bytes":268435456,"cpu_millis":60000,"process_limit":8,
                "cost_limit_microunits":null,"currency":null,"require_hard_cost_enforcement":false}
        });
        let binding: domain::ProjectBinding = serde_json::from_value(binding).unwrap();
        let observation = domain::BindingObservation {
            repository_id: binding.repository_id,
            graph_workspace_id: binding.graph_workspace_id,
            repository_adapter_reference: binding.repository_adapter_reference.clone(),
            graph_adapter_reference: binding.graph_adapter_reference.clone(),
            repository: domain::ExternalStatus::Verified,
            graph: domain::ExternalStatus::Verified,
            repository_generation: Some(binding.repository_binding_generation),
            observed_at_ms: NOW as u64,
            expires_at_ms: NOW as u64 + 30_000,
        };
        // The insert trigger creates the project supervisor's scope.
        sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,$3,$4)")
            .bind(project)
            .bind(json!(binding))
            .bind(NOW)
            .bind(json!(observation))
            .execute(&pool)
            .await
            .unwrap();
        let namespace = Namespace {
            namespace_id: Uuid::new_v4(),
            generation: 1,
            name: "delivery".into(),
            workspace_id: binding.graph_workspace_id,
            project_id: project,
            owner_user_id: owner,
        };
        let report = Uuid::new_v4();
        let waits = [Uuid::new_v4(), Uuid::new_v4()];
        let mut tx = pool.begin().await.unwrap();
        // Fixture construction only: rows stand in for onboarding and the playbook.
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO repository_onboardings(operation_id,actor_id,request_digest,project_id,repository_id,step,state,created_at_ms,updated_at_ms) VALUES($1,$2,repeat('b',64),$3,$4,'bound',$5,$6,$6)")
            .bind(Uuid::new_v4()).bind(owner).bind(project).bind(repository)
            .bind(json!({"binding_generation":1,"default_branch":"main",
                "request":{"github":{"owner":"aq","name":"fixture"}}}))
            .bind(NOW).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest) VALUES($1,1,'delivery',$2,$3,$4,repeat('a',64),repeat('b',64))")
            .bind(namespace.namespace_id).bind(namespace.workspace_id).bind(project).bind(owner)
            .execute(&mut *tx).await.unwrap();
        let operation = "INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms,observed_at_ms) VALUES($1,$2,1,$3,$4,$5,1,$6,$7,$8,1,$9,$10)";
        let request = json!({"project": project, "task": task, "pull_request": BACKING,
            "result_ready": {"result_id": report, "task_id": task}});
        for (id, intent, command, status, output) in [
            (
                Uuid::new_v4(),
                "open",
                "pull_request.open",
                "opened",
                Some(json!({"number": BACKING})),
            ),
            (
                waits[0],
                "checks",
                "pull_request.await_checks",
                "running",
                None,
            ),
            (waits[1], "merge", "pull_request.merge", "running", None),
        ] {
            sqlx::query(operation)
                .bind(id)
                .bind(namespace.namespace_id)
                .bind(intent)
                .bind(command)
                .bind(task.to_string())
                .bind(&request)
                .bind(status)
                .bind(output)
                .bind((status != "running").then_some(1_i64))
                .bind(NOW - 1)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,updated_at_ms) VALUES($1,$2,'https://github.com/aq/fixture/pull/615','open','mergeable','passed',1)")
            .bind(task).bind(BACKING as i64).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        Self {
            _db: db,
            _dir: dir,
            state,
            pool,
            admin,
            machine,
            forge,
            project,
            repository,
            task,
            report,
            namespace,
            waits,
        }
    }

    async fn command(
        &self,
        token: Option<&str>,
        name: &str,
        request: Value,
    ) -> (StatusCode, String) {
        let (router, builder) = match token {
            None => (&self.admin, Request::builder().header("X-AQ-Request", "1")),
            Some(token) => (
                &self.machine,
                Request::builder().header("authorization", format!("Bearer {token}")),
            ),
        };
        let response = router
            .clone()
            .oneshot(
                builder
                    .method("POST")
                    .uri(format!("/api/v1/commands/{name}"))
                    .header("content-type", "application/json")
                    .body(Body::from(request.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        let token = self.forge.lock().unwrap().token.clone();
        assert!(!text.contains(&token), "the App token leaked: {text}");
        (status, text)
    }

    fn calls(&self) -> Vec<String> {
        self.forge.lock().unwrap().calls.clone()
    }

    /// The intervention's own audit rows. The command layer also audits each
    /// call under the same command and grant, with an empty target.
    async fn audits(&self, command: &str) -> Vec<Value> {
        sqlx::query_scalar("SELECT to_jsonb(a) FROM command_audit a WHERE command=$1 AND grant_operation='pull_request.admin' AND target ? 'action' ORDER BY recorded_at_ms,audit_id")
            .bind(command)
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    async fn complete_waits(&self, expected_merge: &str, diagnostic: Option<&str>) {
        let operations = Operations(&self.namespace);
        let driver = DeliveryRuns {
            pool: &self.pool,
            namespace: &self.namespace,
            installation_routing: false,
            results: &PgDelivery(self.pool.clone()),
            operations: &aq_server::playbooks::host_adapters::ServerDelivery::new(
                self.state.clone(),
            ),
        };
        let mut tx = self.pool.begin().await.unwrap();
        assert!(
            aq_delivery::retained_publication::in_flight_operation(&mut tx, self.report, None)
                .await
                .unwrap()
                .is_some()
        );
        for (id, expected) in self.waits.into_iter().zip(["closed", expected_merge]) {
            let mut op = operations.load(&mut *tx, id).await.unwrap().unwrap();
            // The driver may have loaded the operation before the intervention.
            op.request
                .as_object_mut()
                .unwrap()
                .remove("pull_request_intervention");
            let answer = driver
                .step(&mut tx, id, &op.command, &op.request, || Ok(NOW))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(answer.outcome, expected);
            if op.command == "pull_request.merge" {
                assert_eq!(answer.diagnostic, diagnostic);
                if expected == "refused" {
                    assert_eq!(answer.output["reason"], "no_pull_request");
                }
            }
            let result = HostResult {
                outcome: answer.outcome.into(),
                output: answer.output,
            };
            assert!(
                operations
                    .complete(&mut tx, id, &result, NOW, answer.diagnostic)
                    .await
                    .unwrap()
            );
        }
        assert_eq!(
            aq_delivery::retained_publication::in_flight_operation(&mut tx, self.report, None)
                .await
                .unwrap(),
            None
        );
        tx.commit().await.unwrap();
    }
}

fn intervention(project: Uuid, number: u64, operation: Uuid, reason: &str) -> Value {
    json!({"operation_id": operation, "reason": reason,
        "params": {"project_id": project, "number": number}})
}

/// Seed the attempt/report facts the worker and receipt writer would retain.
/// Only the original report names a pushed head.
async fn retained_report(
    f: &Fixture,
    report: Uuid,
    changed: bool,
    recorded_at_ms: i64,
) -> (Uuid, String) {
    let (attempt, node) = (Uuid::new_v4(), Uuid::new_v4());
    let mut tx = f.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,state)
                 VALUES($1,$2,$3,$4,$5,'{}')",
    )
    .bind(attempt)
    .bind(f.task)
    .bind(node)
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .execute(&mut *tx)
    .await
    .unwrap();
    let spec = json!({"lifecycle":{"project_id":f.project},
        "task":{"workspace_id":f.namespace.workspace_id},
        "source":{"repository_id":f.repository,"repository_binding_generation":1,
            "resolved_object":{"hex": if changed { "b".repeat(40) } else { "a".repeat(40) }}}});
    sqlx::query("INSERT INTO profiled_launches(attempt_id,decision_id,source_observation_id,launch_binding,launch_manifest,manifest_digest,execution_spec,execution_spec_digest,graph_task_observation,source_binding,offer_expires_at_ms)
                 VALUES($1,$2,$2,'{}','{}',repeat('b',64),$3,repeat('b',64),'{}','{}',$4)")
        .bind(attempt).bind(Uuid::new_v4()).bind(spec).bind(recorded_at_ms)
        .execute(&mut *tx).await.unwrap();
    let revision: String = sqlx::query_scalar(
        "INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,report_bytes,report_digest,receipt_bytes,outcome_artifact_id)
         VALUES($1,$2,$3,$4,$5,encode(sha256($5),'hex'),$6,$7) RETURNING report_digest",
    )
    .bind(report).bind(attempt).bind(node).bind(Uuid::new_v4())
    .bind(json!({"outcome":"success","conclusion": if changed { "Changes made" } else { "Changes: none" }}).to_string().into_bytes())
    .bind(json!({"recorded_at_ms":recorded_at_ms}).to_string().into_bytes()).bind(Uuid::new_v4())
    .fetch_one(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO profiled_result_heads(attempt_id,report_id) VALUES($1,$2)")
        .bind(attempt)
        .bind(report)
        .execute(&mut *tx)
        .await
        .unwrap();
    let task_ref = format!("refs/heads/aq/{}", f.task);
    sqlx::query(
        "INSERT INTO delivery_git_grants(attempt_id,repository_id,base,task_ref)
                 VALUES($1,$2,repeat('b',40),$3)",
    )
    .bind(attempt)
    .bind(f.repository)
    .bind(&task_ref)
    .execute(&mut *tx)
    .await
    .unwrap();
    if changed {
        sqlx::query(
            "INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head)
                     VALUES($1,$2,$3,repeat('a',40))",
        )
        .bind(report)
        .bind(attempt)
        .bind(&task_ref)
        .execute(&mut *tx)
        .await
        .unwrap();
        let request = json!({"task": f.task, "project": f.project, "result_head": "a".repeat(40),
            "result_ready":{"result_id":report,"attempt_id":attempt,"task_id":f.task,"project_id":f.project}});
        sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms)
                     VALUES($1,$2,1,'publish','branch.publish',$3,1,$4,'published',$5,1,$6)")
            .bind(Uuid::new_v4()).bind(f.namespace.namespace_id).bind(f.task.to_string())
            .bind(request).bind(json!({"head":"a".repeat(40)})).bind(recorded_at_ms)
            .execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    (attempt, revision)
}

async fn confirmed_enqueue_retry(f: &Fixture, predecessor: Uuid) {
    let mut tx = f.pool.begin().await.unwrap();
    let operation = Uuid::new_v4();
    let owner = f.namespace.owner_user_id;
    let digest = format!("sha256:{}", "a".repeat(64));
    sqlx::query("INSERT INTO dashboard_operations(operation_id,principal_id,owner_id,kind,scope,request_digest,disposition,response,created_at,updated_at)
        VALUES($1,$2,$2,'task.retry','{}',$3,'confirmed',
          jsonb_build_object('operation_id',$1::text,'request_digest',$3::text,'disposition','confirmed','scope','{}'::jsonb),
          to_timestamp($4::double precision/1000),to_timestamp($4::double precision/1000))")
        .bind(operation).bind(owner).bind(digest).bind(NOW+1)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO owner_task_retry_intents(operation_id,project_id,project_revision,task_id,predecessor,request,next_check_at,released_at)
                 VALUES($1,$2,1,$3,$4,$5,to_timestamp($6::double precision/1000),to_timestamp($6::double precision/1000))")
        .bind(operation).bind(f.project).bind(f.task).bind(predecessor)
        .bind(json!({"payload":{"enqueue":true}})).bind(NOW+1)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(predecessor)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn enqueue_restores_the_original_head_after_a_no_change_retry() {
    use aq_delivery::retained_publication as publication;

    let f = Fixture::new().await;
    let (original, revision) = retained_report(&f, f.report, true, NOW - 1).await;
    let dequeue = intervention(f.project, BACKING, Uuid::new_v4(), "main is red");
    let global = Some(supervisor_token(&f.state, &f.pool, None).await);
    let (status, body) = f
        .command(global.as_deref(), "pull_request.dequeue", dequeue)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(f.forge.lock().unwrap().queue_head.is_none());
    f.complete_waits("not_mergeable", Some("merge_queue_manual_removal"))
        .await;

    confirmed_enqueue_retry(&f, original).await;
    let replacement = Uuid::new_v4();
    retained_report(&f, replacement, false, NOW + 2).await;
    let latest = PgDelivery(f.pool.clone())
        .latest(f.task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest.result_id, replacement);
    assert!(!latest.changed && latest.head.is_empty());

    let head = "a".repeat(40);
    let operation = Uuid::new_v4();
    let mut request = intervention(f.project, BACKING, operation, "main is green");
    request["params"]["expected_head_sha"] = json!(head);
    let (status, body) = f
        .command(global.as_deref(), "pull_request.enqueue", request.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let receipt: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(receipt["forge"], json!({"state":"enqueued","head":head}));
    assert_eq!(receipt["settlement"]["tasks"], json!([f.task]));
    assert_eq!(
        f.forge.lock().unwrap().queue_head.as_deref(),
        Some(head.as_str())
    );
    assert_eq!(f.calls(), ["POST graphql"; 4]);

    let (status, body) = f
        .command(global.as_deref(), "pull_request.enqueue", request.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), receipt);
    request["params"]["expected_head_sha"] = json!("d".repeat(40));
    let (status, body) = f.command(None, "pull_request.enqueue", request).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(f.calls(), ["POST graphql"; 4]);

    let id = publication::identity(
        &mut f.pool.acquire().await.unwrap(),
        f.project,
        f.report,
        &revision,
        f.repository,
    )
    .await
    .unwrap();
    let retained = publication::inspect(&f.pool, &id, None).await.unwrap();
    assert_eq!(retained["identity"]["head"], head);
    assert_eq!(retained["operations"].as_array().unwrap().len(), 1);
    assert_eq!(retained["operations"][0]["status"], "published");
    let audits = f.audits("pull_request.enqueue").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0]["decision"], "allow");
    assert_eq!(audits[0]["target"]["reason"], "main is green");
    assert_eq!(audits[0]["target"]["expected_head_sha"], head);
    assert_eq!(audits[0]["operation_id"], json!(operation));
}

#[tokio::test]
async fn enqueue_requires_the_current_full_head_and_is_audited_on_refusal() {
    let f = Fixture::new().await;
    let mut request = intervention(f.project, BACKING, Uuid::new_v4(), "requeue after CI");
    let (status, body) = f
        .command(None, "pull_request.enqueue", request.clone())
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    request["params"]["expected_head_sha"] = json!("a".repeat(40));
    let project = supervisor_token(&f.state, &f.pool, Some(f.project)).await;
    let (status, body) = f
        .command(Some(&project), "pull_request.enqueue", request.clone())
        .await;
    assert!(
        matches!(status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED),
        "{status} {body}"
    );
    assert!(f.calls().is_empty());

    request["params"]["expected_head_sha"] = json!("d".repeat(40));
    let (status, body) = f.command(None, "pull_request.enqueue", request).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("the pull request head changed"), "{body}");
    assert_eq!(f.calls(), ["POST graphql"]);
    let audits = f.audits("pull_request.enqueue").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0]["decision"], "deny");
    assert_eq!(audits[0]["reason_code"], "forge_refused");
    assert_eq!(audits[0]["target"]["expected_head_sha"], "d".repeat(40));
}

#[tokio::test]
async fn owner_closes_a_backing_pull_request_and_settles_its_publication() {
    let f = Fixture::new().await;
    let operation = Uuid::new_v4();
    let reason = "duplicate of the cancelled task's earlier pull request";
    let request = intervention(f.project, BACKING, operation, reason);
    let (status, body) = f.command(None, "pull_request.close", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["action"], "close");
    assert_eq!(answer["repository"], "aq/fixture");
    assert_eq!(answer["reason"], reason);
    assert_eq!(answer["actor"], "owner");
    assert_eq!(answer["forge"]["state"], "closed");
    assert_eq!(answer["settlement"]["tasks"], json!([f.task]));
    let mut waits = f.waits.to_vec();
    waits.sort();
    assert_eq!(answer["settlement"]["operations"], json!(waits));
    assert_eq!(f.calls(), ["PATCH 615"]);

    // The task's pull request fact reads closed and both waits become due.
    let state: String =
        sqlx::query_scalar("SELECT state FROM delivery_pull_requests WHERE task_id=$1")
            .bind(f.task)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(state, "closed");
    let due: Vec<(String, Option<i64>)> = sqlx::query_as("SELECT status,observed_at_ms FROM playbook_host_operations WHERE operation_id=ANY($1) ORDER BY operation_id")
        .bind(&f.waits[..]).fetch_all(&f.pool).await.unwrap();
    assert_eq!(due, vec![("running".to_owned(), None); 2]);
    f.complete_waits("refused", None).await;

    // Delivery history and the audit log carry the reason and the caller.
    let history = aq_delivery::pull_request_interventions::task_history(&f.pool, f.task, 10)
        .await
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0]["action"], "close");
    assert_eq!(history[0]["reason"], reason);
    assert_eq!(history[0]["actor"], "owner");
    let audits = f.audits("pull_request.close").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0]["decision"], "allow");
    assert_eq!(audits[0]["caller_kind"], "owner");
    assert_eq!(audits[0]["task_id"], json!(f.task));
    assert_eq!(audits[0]["project_id"], json!(f.project));
    assert_eq!(audits[0]["target"]["reason"], reason);
    assert_eq!(audits[0]["target"]["number"], BACKING);
    assert_eq!(audits[0]["operation_id"], json!(operation));

    // A retry replays the first answer without a second forge call; another
    // request under the same operation ID is refused.
    let (status, again) = f.command(None, "pull_request.close", request).await;
    assert_eq!(
        (status, serde_json::from_str::<Value>(&again).unwrap()),
        (StatusCode::OK, answer)
    );
    assert_eq!(f.calls(), ["PATCH 615"]);
    let changed = intervention(f.project, BACKING, operation, "another reason");
    let (status, body) = f.command(None, "pull_request.close", changed).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(f.calls(), ["PATCH 615"]);
}

#[tokio::test]
async fn project_supervisor_operation_show_reads_only_its_projects_delivery_merge() {
    let f = Fixture::new().await;
    let token = supervisor_token(&f.state, &f.pool, Some(f.project)).await;
    let show = |id| {
        f.command(
            Some(&token),
            "operation.show",
            json!({"params":{"operation_id":id}}),
        )
    };
    let merge = f.waits[1];
    let (status, body) = show(merge).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pending: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(pending["data"]["operation_id"], json!(merge));
    assert_eq!(pending["data"]["disposition"], "pending");
    assert_eq!(pending["scope"]["project_id"], json!(f.project));
    assert_eq!(pending["data"]["subject_refs"][0]["id"], json!(f.task));

    sqlx::query("UPDATE playbook_host_operations SET status='refused',output=$2,completed_at_ms=$3 WHERE operation_id=$1")
        .bind(merge).bind(json!({"reason":"head_changed"})).bind(NOW)
        .execute(&f.pool).await.unwrap();
    let (status, body) = show(merge).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let refused: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(refused["data"]["disposition"], "rejected");
    assert_eq!(refused["data"]["reason"], "head_changed");
    assert_eq!(
        refused["data"]["request_digest"],
        pending["data"]["request_digest"]
    );

    sqlx::query(
        "UPDATE playbook_host_operations SET request=request ||
                 jsonb_build_object('project',$2::uuid) WHERE operation_id=$1",
    )
    .bind(merge)
    .bind(Uuid::new_v4())
    .execute(&f.pool)
    .await
    .unwrap();
    for hidden in [merge, f.waits[0], Uuid::new_v4()] {
        let (status, body) = show(hidden).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
    assert!(f.calls().is_empty());
}

#[tokio::test]
async fn global_supervisor_dequeues_and_a_project_supervisor_or_missing_reason_is_refused() {
    let f = Fixture::new().await;
    // No reason: refused before any forge call.
    let mut reasonless = intervention(f.project, BACKING, Uuid::new_v4(), "");
    reasonless.as_object_mut().unwrap().remove("reason");
    let (status, body) = f.command(None, "pull_request.dequeue", reasonless).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let blank = intervention(f.project, BACKING, Uuid::new_v4(), "   ");
    let (status, body) = f.command(None, "pull_request.close", blank).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(f.calls().is_empty());

    // A project supervisor, even of this project, never reaches the route.
    let project = supervisor_token(&f.state, &f.pool, Some(f.project)).await;
    for name in ["pull_request.close", "pull_request.dequeue"] {
        let request = intervention(f.project, BACKING, Uuid::new_v4(), "not mine to close");
        let (status, body) = f.command(Some(&project), name, request).await;
        assert!(
            matches!(status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED),
            "{name}: {status} {body}"
        );
    }
    assert!(f.calls().is_empty());

    let global = supervisor_token(&f.state, &f.pool, None).await;
    let reason = "owner asked to take the duplicate out of the queue";
    let request = intervention(f.project, BACKING, Uuid::new_v4(), reason);
    let (status, body) = f
        .command(Some(&global), "pull_request.dequeue", request)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["actor"], "supervisor");
    assert_eq!(answer["forge"]["state"], "dequeued");
    // Both waits end and the pull request stays open.
    let mut waits = f.waits;
    waits.sort();
    assert_eq!(answer["settlement"]["operations"], json!(waits));
    assert_eq!(f.calls(), ["POST graphql", "POST graphql"]);
    let graphql = f.forge.lock().unwrap().graphql.clone();
    assert_eq!(graphql[1]["variables"], json!({"id": "PR_615"}));
    let state: String =
        sqlx::query_scalar("SELECT state FROM delivery_pull_requests WHERE task_id=$1")
            .bind(f.task)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(state, "open");
    f.complete_waits("not_mergeable", Some("merge_queue_manual_removal"))
        .await;
    assert_eq!(f.calls(), ["POST graphql", "POST graphql"]);
    let history = aq_delivery::pull_request_interventions::task_history(&f.pool, f.task, 10)
        .await
        .unwrap();
    assert_eq!(history[0]["action"], "dequeue");
    assert_eq!(history[0]["reason"], reason);
    // The global supervisor's action log shows it with the reason.
    let logged: Value = sqlx::query_scalar("SELECT to_jsonb(a) FROM supervisor_actions a WHERE command='pull_request.dequeue' AND grant_operation='pull_request.admin' AND target ? 'action'")
        .fetch_one(&f.pool).await.unwrap();
    assert_eq!(logged["decision"], "allow");
    assert_eq!(logged["target"]["reason"], reason);
}

#[tokio::test]
async fn a_forge_refusal_is_audited_and_keeps_no_receipt() {
    let f = Fixture::new().await;
    let operation = Uuid::new_v4();
    let request = intervention(f.project, FORBIDDEN, operation, "close the stale PR");
    let (status, body) = f.command(None, "pull_request.close", request.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body.contains("Resource not accessible by integration"),
        "{body}"
    );
    let audits = f.audits("pull_request.close").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0]["decision"], "deny");
    assert_eq!(audits[0]["reason_code"], "forge_refused");
    assert_eq!(audits[0]["target"]["forge"]["status"], 403);
    assert!(
        !audits[0]
            .to_string()
            .contains(&f.forge.lock().unwrap().token)
    );
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM pull_request_interventions")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(receipts, 0);
    // Nothing was settled: the backing pull request is another one.
    let state: String =
        sqlx::query_scalar("SELECT state FROM delivery_pull_requests WHERE task_id=$1")
            .bind(f.task)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(state, "open");
    // The same operation ID may be retried after a refusal.
    let (status, _) = f.command(None, "pull_request.close", request).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(f.calls(), ["PATCH 616", "PATCH 616"]);
}

#[tokio::test]
async fn enqueue_audits_permission_and_draft_refusals_before_queue_changes() {
    let f = Fixture::new().await;
    for (state, draft, permission_at, http, code) in [
        ("OPEN", true, None, false, "pull_request_draft"),
        ("CLOSED", false, None, false, "forge_refused"),
        ("MERGED", false, None, false, "forge_refused"),
        (
            "OPEN",
            false,
            Some("query("),
            false,
            "app_permission_missing",
        ),
        (
            "OPEN",
            false,
            Some("query("),
            true,
            "app_permission_missing",
        ),
        (
            "OPEN",
            false,
            Some("enqueuePullRequest"),
            false,
            "app_permission_missing",
        ),
        (
            "OPEN",
            false,
            Some("enqueuePullRequest"),
            true,
            "app_permission_missing",
        ),
    ] {
        {
            let mut forge = f.forge.lock().unwrap();
            forge.queue_head = None;
            forge.queue_state = Some(state);
            forge.queue_draft = draft;
            forge.permission_at = permission_at;
            forge.permission_http = http;
            forge.calls.clear();
            forge.graphql.clear();
        }
        let operation = Uuid::new_v4();
        let mut request = intervention(f.project, BACKING, operation, "requeue approved head");
        request["params"]["expected_head_sha"] = json!("a".repeat(40));
        let (status, body) = f.command(None, "pull_request.enqueue", request).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        if code != "forge_refused" {
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["error"], code, "{body}");
        }
        let audits = f.audits("pull_request.enqueue").await;
        let audit = audits
            .iter()
            .find(|a| a["operation_id"] == json!(operation))
            .unwrap();
        assert_eq!(audit["decision"], "deny");
        assert_eq!(audit["reason_code"], code);
        if code != "forge_refused" {
            assert_eq!(audit["target"]["forge"]["error"], code);
        }
        let forge = f.forge.lock().unwrap();
        assert!(forge.queue_head.is_none());
        assert_eq!(
            forge.graphql.len(),
            if permission_at == Some("enqueuePullRequest") {
                2
            } else {
                1
            }
        );
    }
}

/// The same operation recovers after a forge mutation with no usable answer,
/// then replays its durable audit receipt without touching the forge again.
#[tokio::test]
async fn enqueue_null_head_and_uncertain_response_recover_one_mutation_and_receipt() {
    let f = Fixture::new().await;
    for (lost, unavailable) in [(false, false), (false, true), (true, false)] {
        {
            let mut forge = f.forge.lock().unwrap();
            forge.queue_head = None;
            forge.null_queue_head = true;
            forge.lose_enqueue_response = lost;
            forge.unavailable_pull = unavailable;
            forge.calls.clear();
            forge.graphql.clear();
        }
        let operation = Uuid::new_v4();
        let mut request = intervention(f.project, BACKING, operation, "confirm approved head");
        request["params"]["expected_head_sha"] = json!("a".repeat(40));
        let (status, body) = f
            .command(None, "pull_request.enqueue", request.clone())
            .await;
        if lost || unavailable {
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            let audits = f.audits("pull_request.enqueue").await;
            assert!(
                audits
                    .iter()
                    .any(|a| a["operation_id"] == json!(operation) && a["decision"] == "deny")
            );
            // The entry survived the missing response. GitHub has since built
            // its group commit; that SHA is different from the source head.
            let mut forge = f.forge.lock().unwrap();
            forge.null_queue_head = false;
            forge.queue_head = Some("b".repeat(40));
            forge.unavailable_pull = false;
            forge.lose_enqueue_response = false;
        } else {
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let (status, body) = f
            .command(None, "pull_request.enqueue", request.clone())
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let receipt: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(receipt["forge"]["head"], "a".repeat(40));
        assert_eq!(
            receipt["forge"]["state"],
            if lost || unavailable {
                "already_queued"
            } else {
                "enqueued"
            }
        );
        let calls = f.calls();
        let (status, body) = f.command(None, "pull_request.enqueue", request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), receipt);
        assert_eq!(
            f.calls(),
            calls,
            "durable receipt replay makes no forge calls"
        );
        assert_eq!(
            f.forge
                .lock()
                .unwrap()
                .graphql
                .iter()
                .filter(|r| r["query"].as_str().unwrap().contains("enqueuePullRequest"))
                .count(),
            1
        );
        let audits = f.audits("pull_request.enqueue").await;
        assert_eq!(
            audits
                .iter()
                .filter(|a| a["operation_id"] == json!(operation) && a["decision"] == "allow")
                .count(),
            1
        );
    }
}

/// P34: a delivery command from a playbook run the task's own agent started
/// may name only that task, which needs no result; a check wait waits for the
/// pull request head as it is and counts one check run per published head
/// (R20), so a second wait on a head whose first wait timed out is free.
#[tokio::test]
async fn a_task_started_run_acts_only_on_its_own_task_without_a_result() {
    use aq_playbook_host::runner::{Intent, IntentStatus};
    let f = Fixture::new().await;
    let run = "agent-run";
    let mut tx = f.pool.begin().await.unwrap();
    // Fixture construction only: the admission's grant and sealed request.
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO playbook_admissions(namespace_id,generation,request_id,request_digest,engine_key,grant_id,grant_revision,expected_activation_revision,sealed_version,key_id,nonce,ciphertext,created_at_ms,status,receipt,started_by_task,run_depth) VALUES($1,1,$2,repeat('a',64),'agent',$3,1,1,1,'k',decode(repeat('00',12),'hex'),decode(repeat('00',16),'hex'),1,'engine_accepted',$4,$5,1)")
        .bind(f.namespace.namespace_id).bind(Uuid::new_v4()).bind(Uuid::new_v4())
        .bind(json!({"run_id": run})).bind(f.task)
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let catalog = aq_playbook_host::catalog_2_14();
    let intent = |name: &str, input: Value| Intent {
        id: format!("{name}-intent"),
        run: run.into(),
        step: name.replace('.', "-"),
        invocation: 1,
        deadline_at_ms: NOW + 5000,
        command: catalog.commands[name].clone(),
        input_digest: aq_playbook_host::model::digest(&input).unwrap(),
        input,
        authority: aq_playbook_domain::authority(Uuid::new_v4(), 1),
        status: IntentStatus::Dispatched,
        cancel_requested: false,
        cancel_dispatched: false,
        handle: None,
        result: None,
        reason: None,
        late_results: vec![],
        completion_event: None,
        dispatch_sequence: None,
    };
    let operations = aq_server::playbooks::host_adapters::ServerDelivery::new(f.state.clone());
    let runs = DeliveryRuns {
        pool: &f.pool,
        namespace: &f.namespace,
        installation_routing: true,
        results: &PgDelivery(f.pool.clone()),
        operations: &operations,
    };
    let prepare = |intent: Intent| {
        let runs = &runs;
        let pool = f.pool.clone();
        async move {
            let mut conn = pool.acquire().await.unwrap();
            runs.prepare(&mut conn, &intent, run, |_, _| async { Ok(1) }, || Ok(NOW))
                .await
                .unwrap()
        }
    };
    let wait = json!({"task": f.task, "required": ["tests"], "deadline_ms": 60_000});
    // Another task, and a command a check run does not need, are refused. No
    // catalog gives a check wait a refusal, so it answers `closed`.
    let other = json!({"task": Uuid::new_v4(), "required": ["tests"], "deadline_ms": 60_000});
    for (refused, answer) in [
        (
            prepare(intent("pull_request.await_checks", other)).await,
            ("closed", None),
        ),
        (
            prepare(intent(
                "pull_request.merge",
                json!({"task": f.task, "method": "merge", "expected_head_sha": "a".repeat(40)}),
            ))
            .await,
            ("refused", Some("unknown_task")),
        ),
    ] {
        let refused = refused.err().unwrap();
        assert_eq!(
            (
                refused.answer.outcome.as_str(),
                refused.answer.output["reason"].as_str()
            ),
            answer
        );
        // Task 76596966: each refusal says why, not only `unknown_task`.
        assert_eq!(refused.cause.code, "check_run_unserved");
    }
    let prepared = prepare(intent("pull_request.await_checks", wait.clone()))
        .await
        .ok()
        .unwrap();
    let request = prepared.request();
    assert_eq!(request["started_by_task"], json!(f.task.to_string()));
    assert_eq!(request["pull_request"], json!(BACKING));
    assert!(request["result_head"].is_null());
    assert!(request.get("check_target").is_none());
    let counted = || async {
        sqlx::query_scalar::<_, i32>(
            "SELECT check_runs FROM delivery_pull_requests WHERE task_id=$1",
        )
        .bind(f.task)
        .fetch_one(&f.pool)
        .await
        .unwrap()
    };
    // No publication on record: the head is unknown, so the wait counts.
    assert_eq!(counted().await, 1);
    let waited = || async {
        assert!(
            prepare(intent("pull_request.await_checks", wait.clone()))
                .await
                .is_ok()
        );
        counted().await
    };
    let published = |head: char, at: i64| {
        sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms) VALUES($1,$2,1,$3,'branch.publish',$4,1,'{}','published',$5,$6,$6)")
            .bind(Uuid::new_v4())
            .bind(f.namespace.namespace_id)
            .bind(format!("publish-{head}"))
            .bind(f.task.to_string())
            .bind(json!({"head": head.to_string().repeat(40)}))
            .bind(at)
            .execute(&f.pool)
    };
    // A published head counts once, however often it is waited on.
    published('a', NOW).await.unwrap();
    assert_eq!(waited().await, 2);
    assert_eq!(waited().await, 2);
    // A rerun of that head's failed checks starts a new run on it.
    sqlx::query("UPDATE delivery_pull_requests SET check_runs_head=NULL WHERE task_id=$1")
        .bind(f.task)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(waited().await, 3);
    // A new head is a new run.
    published('b', NOW + 1).await.unwrap();
    assert_eq!(waited().await, 4);
    assert_eq!(waited().await, 4);
}

/// Task 312c8c59, production 2026-12-25 (task 67a9f4c8, PR #1145): an older
/// attempt retained a result (owner stop, "Changes: none") and its agent's
/// check run (P34) published the task branch, opened a draft described by
/// that result's conclusion and waited for its checks. Task 76596966,
/// production 2026-12-28: after a send-back, replacement attempts that held
/// the task were refused hosted checks with no reason anyone could see,
/// although the earlier result could no longer be delivered.
///
/// The rule ([`aq_delivery::commands::CheckRunRefusal`]): a check run is
/// refused, with a typed cause naming the result and what clears it, while
/// a retained result is still the task's to deliver (its attempt holds the
/// task, or no other attempt does) or a delivery operation of it still runs.
/// Once a newer attempt holds the task and nothing of the earlier result's
/// delivery runs, the replacement's check run proceeds and leaves that
/// result, its decision and its retained head as they were. A pull request
/// body names exactly the result it publishes.
#[tokio::test]
async fn a_check_run_waits_for_a_deliverable_result_and_runs_after_a_send_back() {
    use aq_playbook_host::runner::{Intent, IntentStatus};
    let f = Fixture::new().await;
    let run = "agent-run";
    let (older, running, node) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (superseded, newest) = (Uuid::new_v4(), Uuid::new_v4());
    let mut tx = f.pool.begin().await.unwrap();
    // Fixture construction only: the admission, the two attempts and the
    // older attempt's retained result. The older attempt holds the task: it
    // stopped and its result waits for delivery.
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO playbook_admissions(namespace_id,generation,request_id,request_digest,engine_key,grant_id,grant_revision,expected_activation_revision,sealed_version,key_id,nonce,ciphertext,created_at_ms,status,receipt,started_by_task,run_depth) VALUES($1,1,$2,repeat('a',64),'agent',$3,1,1,1,'k',decode(repeat('00',12),'hex'),decode(repeat('00',16),'hex'),1,'engine_accepted',$4,$5,1)")
        .bind(f.namespace.namespace_id).bind(Uuid::new_v4()).bind(Uuid::new_v4())
        .bind(json!({"run_id": run})).bind(f.task)
        .execute(&mut *tx).await.unwrap();
    for (attempt, holds) in [(older, true), (running, false)] {
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,gen_random_uuid(),gen_random_uuid(),$4,'{}')")
            .bind(attempt).bind(f.task).bind(node).bind(holds)
            .execute(&mut *tx).await.unwrap();
    }
    for (report, conclusion, at) in [
        (newest, "Changes: none; Final tree matches attempt base", 2),
        (superseded, "An earlier report of the older attempt", 1),
    ] {
        let bytes =
            serde_json::to_vec(&json!({"conclusion": conclusion, "agent_turns": 3})).unwrap();
        let receipt = serde_json::to_vec(&json!({"recorded_at_ms": at})).unwrap();
        sqlx::query("INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,report_bytes,report_digest,receipt_bytes,outcome_artifact_id) VALUES($1,$2,$3,gen_random_uuid(),$4,encode(sha256($4),'hex'),$5,$1)")
            .bind(report).bind(older).bind(node).bind(&bytes).bind(&receipt)
            .execute(&mut *tx).await.unwrap();
    }
    sqlx::query("INSERT INTO profiled_result_heads(attempt_id,report_id) VALUES($1,$2)")
        .bind(older)
        .bind(newest)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let catalog = aq_playbook_host::catalog_2_14();
    let intent = |name: &str, input: Value| Intent {
        id: format!("{name}-intent"),
        run: run.into(),
        step: name.replace('.', "-"),
        invocation: 1,
        deadline_at_ms: NOW + 5000,
        command: catalog.commands[name].clone(),
        input_digest: aq_playbook_host::model::digest(&input).unwrap(),
        input,
        authority: aq_playbook_domain::authority(Uuid::new_v4(), 1),
        status: IntentStatus::Dispatched,
        cancel_requested: false,
        cancel_dispatched: false,
        handle: None,
        result: None,
        reason: None,
        late_results: vec![],
        completion_event: None,
        dispatch_sequence: None,
    };
    let operations = aq_server::playbooks::host_adapters::ServerDelivery::new(f.state.clone());
    let runs = DeliveryRuns {
        pool: &f.pool,
        namespace: &f.namespace,
        installation_routing: true,
        results: &PgDelivery(f.pool.clone()),
        operations: &operations,
    };
    let count = |sql: &'static str| {
        let pool = f.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .bind(f.task)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let pull_requests = "SELECT count(*) FROM delivery_pull_requests WHERE task_id=$1";
    let check_runs =
        "SELECT COALESCE(sum(check_runs),0)::bigint FROM delivery_pull_requests WHERE task_id=$1";
    let operations_sql = "SELECT count(*) FROM playbook_host_operations WHERE subject_id=$1::text";
    let commands = [
        (
            "branch.publish",
            json!({"task": f.task}),
            ("refused", Some("unknown_task")),
        ),
        (
            "pull_request.open",
            json!({"task": f.task}),
            ("refused", Some("unknown_task")),
        ),
        (
            "pull_request.await_checks",
            json!({"task": f.task, "required": ["tests"], "deadline_ms": 60_000}),
            ("closed", None),
        ),
    ];
    // Each command answers its catalog's refusal (a wait, which has no
    // refusal outcome, answers `closed` and waits on nothing) and carries
    // the typed cause the host keeps with the refused effect.
    let refused_all = |code: &'static str| {
        let (runs, commands, intent, f) = (&runs, &commands, &intent, &f);
        let pool = f.pool.clone();
        async move {
            let before = (
                count(pull_requests).await,
                count(check_runs).await,
                count(operations_sql).await,
            );
            let forge_calls = f.forge.lock().unwrap().calls.len();
            let mut causes = vec![];
            for (name, input, answer) in commands.iter().cloned() {
                let mut conn = pool.acquire().await.unwrap();
                let refused = runs
                    .prepare(
                        &mut conn,
                        &intent(name, input),
                        run,
                        |_, _| async { Ok(1) },
                        || Ok(NOW),
                    )
                    .await
                    .unwrap()
                    .err()
                    .unwrap_or_else(|| panic!("{name} was accepted under a deliverable result"));
                assert_eq!(
                    (
                        refused.answer.outcome.as_str(),
                        refused.answer.output["reason"].as_str()
                    ),
                    answer,
                    "{name}"
                );
                assert_eq!(refused.cause.code, code, "{name}");
                causes.push(refused.cause);
            }
            // Nothing was opened, counted or started, and the forge was not called.
            assert_eq!(
                (
                    count(pull_requests).await,
                    count(check_runs).await,
                    count(operations_sql).await,
                ),
                before
            );
            assert_eq!(f.forge.lock().unwrap().calls.len(), forge_calls);
            causes.pop().unwrap()
        }
    };
    let mut conn = f.pool.acquire().await.unwrap();
    assert_eq!(
        aq_delivery::commands::check_run_refusal(&mut conn, f.task)
            .await
            .unwrap(),
        Some(aq_delivery::commands::CheckRunRefusal::RetainedResult {
            attempt: older,
            result: newest
        }),
    );
    drop(conn);

    // 1. The older result is still the task's to deliver: its attempt holds
    // the task. The refusal names the result and the command that clears it.
    let cause = refused_all("check_run_retained_result").await;
    assert!(cause.detail.contains(&newest.to_string()), "{cause:?}");
    assert!(cause.detail.contains(&older.to_string()), "{cause:?}");
    assert!(
        cause.required_action.contains("task.delivery.settle")
            && cause.required_action.contains(&newest.to_string()),
        "{cause:?}"
    );
    // The cause is what inspection reads back from the refused effect row.
    let mut receipt = json!({"reason": "unknown_task"});
    receipt[aq_playbook_domain::host_rejection::REFUSAL_CAUSE] = cause.receipt();
    let shown = aq_playbook_domain::host_rejection::view(&receipt).unwrap();
    assert_eq!(shown, cause.view());
    assert_eq!(
        (shown.class.as_str(), shown.code.as_str()),
        ("permanent", "check_run_retained_result")
    );

    // 2. Send-back: the result is returned (and automatically settled as
    // rework), its attempt released the task and the replacement holds it.
    // A delivery operation of the returned result still runs.
    let waiting = Uuid::new_v4();
    let mut tx = f.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    for (attempt, holds) in [(older, false), (running, true)] {
        sqlx::query("UPDATE execution_attempts SET holds_task=$2 WHERE attempt_id=$1")
            .bind(attempt)
            .bind(holds)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms,update_from_main) VALUES($1,$2,'returned','checks_failed',$3,false)")
        .bind(newest).bind(f.task).bind(NOW)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO profiled_auto_settlements(report_id,attempt_id,policy_actor,disposition,reason,evidence,created_at_ms,updated_at_ms) VALUES($1,$2,'aq.settlement.default-policy@1','rework_required','workspace_expansion_requested','{}',$3,$3)")
        .bind(newest).bind(older).bind(NOW)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,created_at_ms) VALUES($1,$2,1,'returned-wait','pull_request.await_checks',$3,1,$4,'running',$5)")
        .bind(waiting).bind(f.namespace.namespace_id).bind(f.task.to_string())
        .bind(json!({"project": f.project, "task": f.task,
            "result_ready": {"attempt_id": older, "result_id": newest, "task_id": f.task}}))
        .bind(NOW)
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let cause = refused_all("check_run_delivery_running").await;
    assert!(cause.detail.contains(&waiting.to_string()), "{cause:?}");
    assert!(
        cause.required_action.contains(&waiting.to_string()),
        "{cause:?}"
    );
    assert_eq!(cause.view().class, "unavailable");

    // 3. That operation completed. The returned result can no longer be
    // delivered, so the replacement's check run proceeds: nothing names the
    // earlier result, and its decision, settlement and retained head stay.
    let mut conn = f.pool.acquire().await.unwrap();
    let passed = HostResult {
        outcome: "passed".into(),
        output: json!({}),
    };
    assert!(
        Operations(&f.namespace)
            .complete(&mut conn, waiting, &passed, NOW, None)
            .await
            .unwrap()
    );
    assert_eq!(
        aq_delivery::commands::check_run_refusal(&mut conn, f.task)
            .await
            .unwrap(),
        None
    );
    let retained = || async {
        sqlx::query_as::<_, (Uuid, String, Option<String>)>(
            "SELECT h.report_id,d.decision,d.reason FROM profiled_result_heads h
             JOIN delivery_decisions d ON d.result_id=h.report_id WHERE h.attempt_id=$1",
        )
        .bind(older)
        .fetch_one(&f.pool)
        .await
        .unwrap()
    };
    let before = retained().await;
    for (name, input, _) in commands.iter().cloned() {
        let prepared = runs
            .prepare(
                &mut conn,
                &intent(name, input),
                run,
                |_, _| async { Ok(1) },
                || Ok(NOW),
            )
            .await
            .unwrap()
            .unwrap_or_else(|refused| panic!("{name} was refused: {refused:?}"));
        let request = prepared.request();
        assert_eq!(request["started_by_task"], json!(f.task.to_string()));
        // A check run carries no result: it never acts for the returned one.
        assert!(request.get("result_ready").is_none(), "{name}: {request}");
        assert!(request["result_head"].is_null(), "{name}: {request}");
    }
    drop(conn);
    assert_eq!(retained().await, before);
    assert_eq!(
        before,
        (
            newest,
            "returned".to_owned(),
            Some("checks_failed".to_owned())
        )
    );

    // A delivered result's pull request is described by exactly that result,
    // not by the task's latest report; a check run's draft by no result.
    let text = |result| aq_delivery::commands::pull_request_text(&f.pool, f.task, result, None);
    assert_eq!(
        text(Some(superseded)).await.unwrap().1,
        "An earlier report of the older attempt"
    );
    assert_eq!(
        text(Some(newest)).await.unwrap().1,
        "Changes: none; Final tree matches attempt base"
    );
    assert_eq!(
        text(Some(Uuid::new_v4())).await.unwrap().1,
        "",
        "another task's or no report describes nothing"
    );
    assert_eq!(
        text(None).await.unwrap().1,
        aq_delivery::commands::CHECK_RUN_BODY
    );
}
