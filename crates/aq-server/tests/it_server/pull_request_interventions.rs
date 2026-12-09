//! `pull_request.close` and `pull_request.dequeue` (task a7c4e2d1): the owner
//! and the global supervisor close or dequeue a pull request of a project's
//! onboarded repository through AQ's GitHub App, with a reason; a project
//! supervisor is refused. A pull request that backs an AQ publication is
//! settled by the delivery driver. The calls are audited and keep the App
//! token private.
use crate::common::supervisor::supervisor_token;
use aq_playbook_domain::{
    Namespace, delivery_runs::DeliveryRuns, delivery_store::PgDelivery,
    host_operations::Operations, host_values::HostResult,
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
    let graphql = |State(f): State<Shared>, Json(body): Json<Value>| async move {
        let mut f = f.lock().unwrap();
        f.calls.push("POST graphql".into());
        f.graphql.push(body.clone());
        let query = body["query"].as_str().unwrap_or_default();
        Json(if query.contains("dequeuePullRequest") {
            json!({"data": {"dequeuePullRequest": {"mergeQueueEntry": {"state": "QUEUED"}}}})
        } else {
            json!({"data": {"repository": {"pullRequest": {"id": "PR_615", "merged": false,
                "mergeQueueEntry": {"state": "AWAITING_CHECKS"}}}}})
        })
    };
    let app = Router::new()
        .route("/app/installations/42/access_tokens", post(mint))
        .route("/repos/aq/fixture/pulls/{number}", patch(close))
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
        #[cfg(feature = "supervisor_full_access")]
        let machine = aq_server::build_worker_router_with_owner_app(state.clone(), admin.clone());
        #[cfg(not(feature = "supervisor_full_access"))]
        let machine = aq_server::build_worker_router(state.clone());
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

    #[cfg(feature = "supervisor_full_access")]
    {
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
