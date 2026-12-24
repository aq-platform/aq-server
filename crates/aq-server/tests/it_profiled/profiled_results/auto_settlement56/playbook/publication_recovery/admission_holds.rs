use super::*;
use aq_playbook_host::{
    model::digest,
    runner::{EventDisposition, Intent, IntentStatus},
};
use aq_server::{
    AppState,
    playbooks::{
        domain::{GrantScope, Namespace, Result as HostResult},
        host_adapters::{DeliveryOps, GatewayGraph},
        review_domain::{CatalogProfile, HOST10_CAPABILITIES, HOST10_DELIVERY_CAPABILITIES},
        service::{RuntimeOwner, Service},
    },
    protected_storage::{KeyFile, Keyring, ProtectionConfig},
};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use std::os::unix::fs::PermissionsExt;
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

fn hold(project: Uuid, task: Uuid, mode: &str, condition: &str) -> Value {
    json!({"project_id":project,"task_id":task,"operation_id":Uuid::new_v4(),
        "mode":mode,"reason":"Migration order and acceptance checks","release_condition":condition})
}

struct TestOps {
    delivery: Delivery,
    target: DeliveryTarget,
    other_gate: AtomicBool,
    /// Graph's readiness says a prerequisite task is not delivered.
    prerequisites_unmet: AtomicBool,
}

#[async_trait::async_trait]
impl DeliveryOps for TestOps {
    async fn target(&self, _: Uuid) -> HostResult<Option<DeliveryTarget>> {
        Ok(Some(self.target.clone()))
    }
    async fn commands(&self) -> Option<Delivery> {
        Some(self.delivery.clone())
    }
    async fn pull_request_text(&self, _: Uuid, _: Uuid) -> HostResult<(String, String)> {
        Ok(("Migration candidate".into(), "Reviewable result".into()))
    }
    async fn merge_readiness(
        &self,
        _: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        _: &aq_playbook_domain::host10::ResultReady,
    ) -> HostResult<aq_playbook_domain::delivery_runs::MergeReadiness> {
        use aq_playbook_domain::delivery_runs::MergeReadiness;
        Ok(if self.prerequisites_unmet.load(Ordering::SeqCst) {
            MergeReadiness::Held("task_dependencies_unmet")
        } else if self.other_gate.load(Ordering::SeqCst) {
            MergeReadiness::PendingEvidence
        } else {
            MergeReadiness::Proceed
        })
    }
}

struct Host {
    namespace: Namespace,
    service: Service,
    runtime: RuntimeOwner,
    ops: Arc<TestOps>,
    grant: Uuid,
    scope: GrantScope,
}

impl Host {
    async fn new(c: &Case) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("key");
        std::fs::write(&file, [9_u8; 32]).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let keys = Keyring::load(&ProtectionConfig {
            active_key_id: "test".into(),
            keys: vec![KeyFile {
                id: "test".into(),
                file,
            }],
        })
        .unwrap();
        let state = &c.env.f.state;
        let namespace = Namespace {
            namespace_id: Uuid::new_v4(),
            generation: 1,
            name: "delivery-admission-holds".into(),
            workspace_id: c.env.f.selection.lineage.workspace_id,
            project_id: c.id.project_id,
            owner_user_id: c.env.f.actor,
        };
        let ops = Arc::new(TestOps {
            delivery: c.delivery.clone(),
            target: c.target.clone(),
            other_gate: AtomicBool::new(false),
            prerequisites_unmet: AtomicBool::new(false),
        });
        let graph = Arc::new(GatewayGraph(state.agent_access.clone().unwrap()));
        let service = Service::new_host2(
            state,
            namespace.clone(),
            Arc::new(keys),
            CatalogProfile::Host10,
            graph,
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .with_delivery_ops(ops.clone());
        service.initialize(c.env.f.actor).await.unwrap();
        sqlx::query("INSERT INTO playbook_engine_bindings VALUES($1,1,'aq.delivery','fixture',$2)")
            .bind(namespace.namespace_id)
            .bind(NOW as i64)
            .execute(&c.pool)
            .await
            .unwrap();
        let grant = Uuid::new_v4();
        let scope = GrantScope {
            workspace_id: namespace.workspace_id,
            project_id: namespace.project_id,
            recipients: vec![],
            capabilities: HOST10_CAPABILITIES
                .iter()
                .chain(&HOST10_DELIVERY_CAPABILITIES)
                .map(|name| name.to_string())
                .collect(),
        };
        service
            .grant(c.env.f.actor, grant, scope.clone(), NOW as i64 + 86_400_000)
            .await
            .unwrap();
        let runtime = service.adopt_runtime(Uuid::new_v4(), 0).await.unwrap();
        Self {
            namespace,
            service,
            runtime,
            ops,
            grant,
            scope,
        }
    }

    async fn announce(&self, result: Uuid) -> String {
        assert_eq!(
            self.service
                .collect_result_ready(&self.runtime, 8)
                .await
                .unwrap(),
            1
        );
        let (_, id, event) = self
            .service
            .outbox(&self.runtime, 0, 32)
            .await
            .unwrap()
            .into_iter()
            .find(|(_, _, e)| e.payload["result_id"] == json!(result))
            .unwrap();
        let key = digest(&(&event.producer, 0_u64, &event.event_id)).unwrap();
        let run = format!("event-{key}");
        self.service
            .acknowledge_event(
                &self.runtime,
                id,
                EventDisposition {
                    key,
                    duplicate: false,
                    destinations: 1,
                },
                false,
            )
            .await
            .unwrap();
        self.service
            .record_delivery_runs(&self.runtime, id, &event, &json!([run]))
            .await
            .unwrap();
        run
    }

    fn intent(&self, c: &Case, run: &str, name: &str, fields: Value) -> Intent {
        let now = (c.env.f.state.clock)().timestamp_millis();
        let mut input = fields;
        input["task"] = json!(c.id.task_id);
        Intent {
            id: Uuid::new_v4().to_string(),
            run: run.into(),
            step: name.replace('.', "-"),
            invocation: 1,
            deadline_at_ms: now + 5000,
            command: CatalogProfile::Host10.registry().commands[name].clone(),
            input_digest: digest(&input).unwrap(),
            input,
            authority: CatalogProfile::Host10
                .authority(self.grant, 1, &self.scope)
                .unwrap(),
            status: IntentStatus::Dispatched,
            cancel_requested: false,
            cancel_dispatched: false,
            handle: None,
            result: None,
            reason: None,
            late_results: vec![],
            completion_event: None,
            dispatch_sequence: None,
        }
    }

    async fn accept(&self, intent: &Intent) -> Value {
        let answer = self
            .service
            .host_dispatch(&self.runtime, self.grant, 1, intent)
            .await
            .unwrap();
        assert_eq!(answer.outcome, "accepted", "{answer:?}");
        answer.output["handle"].clone()
    }

    async fn pass(&self) -> usize {
        self.service
            .collect_delivery_operations(&self.runtime, 8)
            .await
            .unwrap()
    }

    async fn publish_and_check(&self, c: &Case, run: &str, head: &str) {
        for (name, fields) in [
            ("branch.publish", json!({})),
            ("pull_request.open", json!({})),
            ("pull_request.await_checks", json!({"deadline_ms":600_000})),
        ] {
            if name == "pull_request.open" {
                *c.forge.branch.lock().unwrap() = Some(Some(head.into()));
            }
            self.accept(&self.intent(c, run, name, fields)).await;
            assert_eq!(self.pass().await, 1, "{name}");
        }
    }
}

fn release(c: &Case, hold: &Value, result: Uuid, head: Option<&str>) -> Value {
    let mut params = json!({"project_id":c.id.project_id,"task_id":c.id.task_id,
        "operation_id":Uuid::new_v4(),"hold_id":hold["operation_id"],"result_id":result,
        "evidence":"Predecessor is integrated and the required PostgreSQL checks passed"});
    if let Some(head) = head {
        params["pull_request"] = json!(1);
        params["published_head"] = json!(head);
    }
    params
}

async fn apply(c: &Case, name: &str, params: Value) -> Value {
    let (status, evidence) = command(&c.env.f.state, name, params).await;
    assert_eq!(status, StatusCode::OK, "{name}: {evidence}");
    evidence
}

async fn assert_no_enqueue(c: &Case) {
    let dispatched: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM playbook_host_operations WHERE command_name='pull_request.merge'
            AND request?'delivery_admission_started'",
    )
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(
        dispatched, 0,
        "no merge operation crossed the dispatch boundary"
    );
    assert!(c.forge.enqueues.lock().unwrap().is_empty());
}

fn poll_again(c: &Case) {
    let interval = aq_role_settings::delivery::DeliveryLimits::default().github_poll_interval_ms;
    c.env.f.time.fetch_add(interval as i64, Ordering::SeqCst);
}

#[tokio::test]
async fn first_result_waits_for_publication_and_queue_approvals_with_green_checks() {
    let (mut f, _, report) = Box::pin(prepare_with_policy_checks(
        true,
        true,
        None,
        false,
        Some(default_policy("required")),
        true,
    ))
    .await;
    let lineage = &f.selection.lineage;
    let publication = hold(
        lineage.project_id,
        lineage.task_id,
        "publish",
        "migration predecessor integrated",
    );
    let queue = hold(
        lineage.project_id,
        lineage.task_id,
        "queue",
        "seven PostgreSQL checks passed",
    );
    let context = settlement_owner39::graph_context(&f);
    let graph_before = GraphPeer::install(
        &mut f,
        context["node"]["version"].as_u64().unwrap(),
        StatusCode::OK,
    )
    .await;
    for permit in [&publication, &queue] {
        let (status, saved) = command(&f.state, "task.delivery.hold", permit.clone()).await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["activation"]["result_id"], Value::Null);
        assert_eq!(saved["owner"]["id"], json!(f.actor));
    }
    drop(graph_before);
    let env = Box::pin(finish_auto_env(
        f,
        report,
        StatusCode::OK,
        ReportSource::Pushed { changed: true },
    ))
    .await;
    let c = Box::pin(Case::of(env)).await;
    let host = Host::new(&c).await;
    let run = host.announce(c.id.report_id).await;
    let publish = host.intent(&c, &run, "branch.publish", json!({}));
    host.accept(&publish).await;
    assert_eq!(host.pass().await, 0);
    assert!(c.pushes().is_empty());
    assert!(c.forge.opened.lock().unwrap().is_empty());
    assert!(c.env.holds_task().await);
    assert_no_enqueue(&c).await;

    let scope = json!({"project_id":c.id.project_id,"task_id":c.id.task_id});
    let work = apply(&c, "task.work", scope.clone()).await;
    let schema: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/human-graph/v1/schema.json"
    )))
    .unwrap();
    assert!(
        aq_agent_api::check(&schema, &schema, &work),
        "schema: {work}"
    );
    let show = apply(&c, "task.delivery.show", scope).await;
    assert_eq!(show["holds"], work["data"]["delivery_holds"]);
    let delivery = apply(
        &c,
        "result.publication.show",
        json!({"project_id":c.id.project_id,"report_id":c.id.report_id,"revision":c.id.revision,
            "repository_id":c.id.repository_id}),
    )
    .await;
    assert_eq!(delivery["delivery_holds"], show["holds"]);
    let holds = show["holds"].as_array().unwrap();
    for input in [&publication, &queue] {
        let saved = holds
            .iter()
            .find(|h| h["hold_id"] == input["operation_id"])
            .unwrap();
        assert_eq!(saved["active"], true);
        assert_eq!(saved["reason"], input["reason"]);
        assert_eq!(saved["release_condition"], input["release_condition"]);
        assert_eq!(saved["owner"]["id"], json!(c.env.f.actor));
        assert!(
            work["data"]["readiness"]["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|reason| reason["hold_id"] == saved["hold_id"]
                    && reason["wake_condition"] == saved["release_condition"])
        );
    }

    apply(
        &c,
        "task.delivery.release",
        release(&c, &publication, c.id.report_id, None),
    )
    .await;
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    c.forge.green_queue.store(true, Ordering::SeqCst);
    *c.forge.branch.lock().unwrap() = Some(None);
    assert_eq!(host.pass().await, 1);
    assert_eq!(c.pushes().len(), 1);
    *c.forge.branch.lock().unwrap() = Some(Some(c.id.head.clone()));
    for (name, fields) in [
        ("pull_request.open", json!({})),
        ("pull_request.await_checks", json!({"deadline_ms":600_000})),
    ] {
        host.accept(&host.intent(&c, &run, name, fields)).await;
        assert_eq!(host.pass().await, 1);
    }
    let green: (String, String) =
        sqlx::query_as("SELECT state,checks_state FROM delivery_pull_requests WHERE task_id=$1")
            .bind(c.id.task_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(green, ("open".into(), "passed".into()));

    let merge = host.intent(
        &c,
        &run,
        "pull_request.merge",
        json!({"method":"merge","expected_head_sha":c.id.head}),
    );
    let operation = host.accept(&merge).await;
    assert_eq!(host.accept(&merge).await, operation);
    assert_eq!(host.pass().await, 0);
    assert_no_enqueue(&c).await;

    let approval = release(&c, &queue, c.id.report_id, Some(&c.id.head));
    host.ops.other_gate.store(true, Ordering::SeqCst);
    let saved = apply(&c, "task.delivery.release", approval.clone()).await;
    assert_eq!(saved["actor"]["id"], json!(c.env.f.actor));
    assert_eq!(saved["evidence"], approval["evidence"]);
    assert_eq!(apply(&c, "task.delivery.release", approval).await, saved);
    assert_eq!(host.pass().await, 0);
    assert_no_enqueue(&c).await;

    host.ops.other_gate.store(false, Ordering::SeqCst);
    poll_again(&c);
    assert_eq!(host.pass().await, 0);
    assert_eq!(
        c.forge.enqueues.lock().unwrap().as_slice(),
        std::slice::from_ref(&c.id.head),
    );
    // Replaying the same host intent or admitting another run for this event
    // cannot send a second write, even when observing it yields no receipt.
    assert_eq!(host.accept(&merge).await, operation);
    let duplicate = host.intent(&c, &run, "pull_request.merge", merge.input.clone());
    assert_ne!(host.accept(&duplicate).await, operation);
    poll_again(&c);
    assert_eq!(host.pass().await, 0);
    assert_eq!(c.forge.enqueues.lock().unwrap().len(), 1);
    let receipts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM delivery_approved_merge_dispatches")
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(receipts, 1);
}

#[tokio::test]
async fn a_correction_cannot_spend_an_approval_for_the_old_report_or_head() {
    let c = Box::pin(Case::new()).await;
    let queue = hold(
        c.id.project_id,
        c.id.task_id,
        "queue",
        "acceptance checks on the reviewed head",
    );
    apply(&c, "task.delivery.hold", queue.clone()).await;
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    c.forge.green_queue.store(true, Ordering::SeqCst);
    *c.forge.branch.lock().unwrap() = Some(None);
    let host = Host::new(&c).await;
    let old_run = host.announce(c.id.report_id).await;
    host.publish_and_check(&c, &old_run, &c.id.head).await;
    let old_merge = host.intent(
        &c,
        &old_run,
        "pull_request.merge",
        json!({"method":"merge","expected_head_sha":c.id.head}),
    );
    host.accept(&old_merge).await;
    let old = release(&c, &queue, c.id.report_id, Some(&c.id.head));
    let saved = apply(&c, "task.delivery.release", old.clone()).await;

    // A native corrected report replaces the current result on the attempt.
    let mut corrected = c.env.report.clone();
    corrected.operation_id = Uuid::new_v4();
    corrected.report_id = Uuid::new_v4();
    corrected.supersedes = Some(c.id.report_id);
    let head = "5".repeat(40);
    let task_ref = c.env._task_ref.as_ref().unwrap();
    *task_ref.at.lock().unwrap() = Some(head.clone());
    let headers = crate::profiled_results::pushed_ref::headers(
        &aq_delivery::git_grant::Pushed::At(aq_delivery::git_grant::PushedRef {
            reference: task_ref.task_ref.clone(),
            head: head.clone(),
        }),
    );
    poll_again(&c);
    let auth = context(&c.env.f).await;
    results::record_pushed(&c.env.f.state, &auth, &corrected, &headers)
        .await
        .unwrap();
    assert_eq!(host.pass().await, 1, "the old operation ends as stale");
    let new_run = host.announce(corrected.report_id).await;
    host.publish_and_check(&c, &new_run, &head).await;
    let new_merge = host.intent(
        &c,
        &new_run,
        "pull_request.merge",
        json!({"method":"merge","expected_head_sha":head}),
    );
    host.accept(&new_merge).await;
    assert_eq!(host.pass().await, 0);
    assert_no_enqueue(&c).await;

    assert_eq!(
        apply(&c, "task.delivery.release", old.clone()).await,
        saved,
        "the audit is immutable"
    );
    let mut stale = old;
    stale["operation_id"] = json!(Uuid::new_v4());
    assert_eq!(
        command(&c.env.f.state, "task.delivery.release", stale)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let stale_head = release(&c, &queue, corrected.report_id, Some(&c.id.head));
    assert_eq!(
        command(&c.env.f.state, "task.delivery.release", stale_head)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let mut wrong_hold = release(&c, &queue, corrected.report_id, Some(&head));
    wrong_hold["hold_id"] = json!(Uuid::new_v4());
    assert_eq!(
        command(&c.env.f.state, "task.delivery.release", wrong_hold)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_no_enqueue(&c).await;

    let approval = release(&c, &queue, corrected.report_id, Some(&head));
    apply(&c, "task.delivery.release", approval).await;
    assert_eq!(host.pass().await, 0);
    assert_eq!(*c.forge.enqueues.lock().unwrap(), [head]);
}

#[tokio::test]
async fn a_racing_publish_and_hold_are_ordered_at_dispatch() {
    let c = Box::pin(Case::new()).await;
    let host = Host::new(&c).await;
    let run = host.announce(c.id.report_id).await;
    host.accept(&host.intent(&c, &run, "branch.publish", json!({})))
        .await;
    *c.forge.branch.lock().unwrap() = Some(None);
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    let entered = Arc::new(tokio::sync::Barrier::new(2));
    let resume = Arc::new(tokio::sync::Barrier::new(2));
    *c.journal.publish_barriers.lock().unwrap() = Some((entered.clone(), resume.clone()));
    let dispatch = host.pass();
    tokio::pin!(dispatch);
    tokio::select! {
        finished = &mut dispatch => panic!("publication stopped before its dispatch: {finished}"),
        _ = entered.wait() => {}
    }
    let activation = async {
        let request = hold(
            c.id.project_id,
            c.id.task_id,
            "publish",
            "migration predecessor integrated",
        );
        let activate = command(&c.env.f.state, "task.delivery.hold", request);
        tokio::pin!(activate);
        let waiting = async {
            loop {
                if sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING(pid)
                     WHERE a.datname=current_database() AND l.locktype='advisory' AND NOT l.granted)",
                ).fetch_one(&c.pool).await.unwrap() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            premature = &mut activate => panic!("activation should wait for the dispatch: {premature:?}"),
            () = waiting => {}
        }
        resume.wait().await;
        activate.await
    };
    let (finished, (status, refusal)) = tokio::join!(dispatch, activation);
    assert_eq!(finished, 1);
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(c.pushes().len(), 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM delivery_admission_holds")
            .fetch_one(&c.pool)
            .await
            .unwrap(),
        0
    );
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn a_supervisor_queue_hold_requires_approval_of_the_published_head() {
    use crate::common::supervisor::{supervised, supervisor_token};

    let c = Box::pin(Case::new()).await;
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    c.forge.green_queue.store(true, Ordering::SeqCst);
    *c.forge.branch.lock().unwrap() = Some(None);
    let host = Host::new(&c).await;
    let run = host.announce(c.id.report_id).await;
    host.publish_and_check(&c, &run, &c.id.head).await;
    let merge = host.intent(
        &c,
        &run,
        "pull_request.merge",
        json!({"method":"merge","expected_head_sha":c.id.head}),
    );
    host.accept(&merge).await;

    let state = &c.env.f.state;
    let token = supervisor_token(state, &c.pool, None).await;
    let machine = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state.clone()),
    );
    let request = hold(
        c.id.project_id,
        c.id.task_id,
        "queue",
        "review the published head",
    );
    let (status, saved) = supervised(&machine, &token, "task.delivery.hold", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["owner"]["kind"], "supervisor");
    assert_eq!(host.pass().await, 0);
    assert_no_enqueue(&c).await;

    let moved = "5".repeat(40);
    sqlx::query("UPDATE delivery_pull_requests SET checks_head=$2 WHERE task_id=$1")
        .bind(c.id.task_id)
        .bind(&moved)
        .execute(&c.pool)
        .await
        .unwrap();
    let approval = release(&c, &request, c.id.report_id, Some(&moved));
    let (status, refused) = supervised(&machine, &token, "task.delivery.release", approval).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_no_enqueue(&c).await;

    let approval = release(&c, &request, c.id.report_id, Some(&c.id.head));
    let (status, saved) = supervised(&machine, &token, "task.delivery.release", approval).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    poll_again(&c);
    assert_eq!(host.pass().await, 0);
    assert_eq!(
        c.forge.enqueues.lock().unwrap().as_slice(),
        std::slice::from_ref(&c.id.head)
    );
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn a_project_supervisor_releases_only_its_own_task_with_attributed_evidence() {
    use crate::common::supervisor::{supervised, supervisor_token};

    let c = Box::pin(Case::new()).await;
    let state = &c.env.f.state;
    let token = supervisor_token(state, &c.pool, Some(c.id.project_id)).await;
    let owner_app = aq_server::build_admin_router(state.clone());
    let machine = aq_server::build_worker_router_with_owner_app(state.clone(), owner_app);
    let request = hold(
        c.id.project_id,
        c.id.task_id,
        "publish",
        "migration order confirmed",
    );
    let (status, recorded) =
        supervised(&machine, &token, "task.delivery.hold", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{recorded}");
    assert_eq!(recorded["owner"]["kind"], "supervisor");
    let approval = release(&c, &request, c.id.report_id, None);
    let mut outside = approval.clone();
    outside["project_id"] = json!(Uuid::new_v4());
    let (status, body) = supervised(&machine, &token, "task.delivery.release", outside).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, saved) = supervised(&machine, &token, "task.delivery.release", approval).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["actor"], recorded["owner"]);
    assert_eq!(saved["result_id"], json!(c.id.report_id));
    assert!(c.pushes().is_empty());
}

async fn held_merge() -> (Case, Host) {
    let c = Box::pin(Case::new()).await;
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    c.forge.green_queue.store(true, Ordering::SeqCst);
    *c.forge.branch.lock().unwrap() = Some(None);
    let host = Host::new(&c).await;
    let run = host.announce(c.id.report_id).await;
    host.publish_and_check(&c, &run, &c.id.head).await;
    let merge = host.intent(
        &c,
        &run,
        "pull_request.merge",
        json!({"method":"merge","expected_head_sha":c.id.head}),
    );
    host.accept(&merge).await;
    let queue = hold(
        c.id.project_id,
        c.id.task_id,
        "queue",
        "review the exact published head",
    );
    apply(&c, "task.delivery.hold", queue).await;
    assert_eq!(host.pass().await, 0);
    assert_no_enqueue(&c).await;
    (c, host)
}

#[tokio::test]
async fn a_different_merged_head_ends_only_the_wait_and_preserves_owner_review() {
    let (c, host) = Box::pin(held_merge()).await;
    // Missing forge evidence is inconclusive. Polling again before the
    // probe interval must not cause another forge read.
    poll_again(&c);
    assert_eq!(host.pass().await, 0);
    assert_eq!(c.forge.merge_reads.load(Ordering::SeqCst), 1);
    let new_head = "5".repeat(40);
    assert_ne!(c.id.head, new_head);
    let mut pr = Forge::pull_request(1, &new_head);
    pr.state = aq_delivery::PullRequestState::Merged;
    *c.forge.merge_observation.lock().unwrap() = Some(aq_delivery::TaskPullRequest {
        pull_request: pr,
        head_branch: format!("aq/{}", c.id.task_id),
        merge_sha: Some("6".repeat(40)),
    });
    poll_again(&c);
    assert_eq!(host.pass().await, 0);
    assert_eq!(c.forge.merge_reads.load(Ordering::SeqCst), 1);
    c.env.f.time.fetch_add(300_000, Ordering::SeqCst);
    // Simulate a crash after the held decision commits but before the
    // command completion is sealed. The next driver pass seals it once.
    let (operation, request): (Uuid, Value) = sqlx::query_as(
        "SELECT operation_id,request FROM playbook_host_operations
         WHERE command_name='pull_request.merge' AND subject_id=$1",
    )
    .bind(c.id.task_id.to_string())
    .fetch_one(&c.pool)
    .await
    .unwrap();
    let driver = aq_playbook_domain::delivery_runs::DeliveryRuns {
        pool: &c.pool,
        namespace: &host.namespace,
        installation_routing: false,
        results: &aq_playbook_domain::delivery_store::PgDelivery(c.pool.clone()),
        operations: host.ops.as_ref(),
    };
    let answer = driver
        .dispatch(operation, "pull_request.merge", &request, || {
            Ok((c.env.f.state.clock)().timestamp_millis())
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.diagnostic, Some("obsolete_merge_wait"));
    *c.forge.merge_observation.lock().unwrap() = None;
    assert_eq!(host.pass().await, 1);
    assert_eq!(host.pass().await, 0);
    assert_eq!(c.forge.merge_reads.load(Ordering::SeqCst), 2);
    let (status, detail): (String, String) = sqlx::query_as(
        "SELECT status,request->>'obsolete_merge_wait' FROM playbook_host_operations
         WHERE command_name='pull_request.merge' AND subject_id=$1",
    )
    .bind(c.id.task_id.to_string())
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(status, "not_mergeable");
    assert!(detail.contains(&new_head) && detail.contains(&c.id.head));
    assert!(detail.contains("result.delivery.correction.show"));
    let decision: (String, String, String) =
        sqlx::query_as("SELECT decision,reason,detail FROM delivery_decisions WHERE result_id=$1")
            .bind(c.id.report_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(decision, ("held".into(), "policy".into(), detail));
    let mut conn = c.pool.acquire().await.unwrap();
    assert!(
        !publication::in_flight(&mut conn, c.id.report_id, None)
            .await
            .unwrap()
    );
    drop(conn);
    let untouched: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_admission_holds WHERE task_id=$1 AND mode='queue')
          AND NOT EXISTS(SELECT 1 FROM delivery_admission_releases WHERE result_id=$2)
          AND NOT EXISTS(SELECT 1 FROM delivery_approved_merge_dispatches WHERE result_id=$2)
          AND NOT EXISTS(SELECT 1 FROM delivery_merge_evidence WHERE result_id=$2)
          AND NOT EXISTS(SELECT 1 FROM profiled_auto_settlements WHERE report_id=$2 AND disposition<>'held')")
        .bind(c.id.task_id)
    .bind(c.id.report_id)
    .fetch_one(&c.pool)
    .await.unwrap();
    assert!(untouched && c.env.holds_task().await);
    assert_no_enqueue(&c).await;
    assert_eq!(c.pushes().len(), 1);
    assert_eq!(
        host.service
            .collect_result_ready(&host.runtime, 8)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn a_held_merge_with_prior_dispatch_or_an_existing_decision_is_not_probed() {
    let (c, host) = Box::pin(held_merge()).await;
    // Even if a legacy operation still says it waited, it cannot be
    // retired once there might have been a dispatch.
    sqlx::query("UPDATE playbook_host_operations SET request=request || jsonb_build_object('delivery_admission_started',1)
                 WHERE command_name='pull_request.merge' AND subject_id=$1")
        .bind(c.id.task_id.to_string()).execute(&c.pool).await.unwrap();
    poll_again(&c);
    assert_eq!(host.pass().await, 0);
    assert_eq!(c.forge.merge_reads.load(Ordering::SeqCst), 0);
    sqlx::query(
        "UPDATE playbook_host_operations SET request=request - 'delivery_admission_started'
                 WHERE command_name='pull_request.merge' AND subject_id=$1",
    )
    .bind(c.id.task_id.to_string())
    .execute(&c.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms)
                 VALUES($1,$2,'held','returns_exhausted',$3)",
    )
    .bind(c.id.report_id)
    .bind(c.id.task_id)
    .bind(NOW as i64)
    .execute(&c.pool)
    .await
    .unwrap();
    poll_again(&c);
    assert_eq!(host.pass().await, 0);
    assert_eq!(c.forge.merge_reads.load(Ordering::SeqCst), 0);
    let reason: String =
        sqlx::query_scalar("SELECT reason FROM delivery_decisions WHERE result_id=$1")
            .bind(c.id.report_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(reason, "returns_exhausted");
    assert_no_enqueue(&c).await;
    assert!(c.env.holds_task().await);
}

#[path = "admission_holds/external_wait.rs"]
mod external_wait;

#[path = "admission_holds/diagnosis_retry.rs"]
mod diagnosis_retry;

#[path = "admission_holds/held_custody.rs"]
mod held_custody;

#[path = "admission_holds/retained_retry.rs"]
mod retained_retry;

#[path = "admission_holds/same_pr.rs"]
mod same_pr;
