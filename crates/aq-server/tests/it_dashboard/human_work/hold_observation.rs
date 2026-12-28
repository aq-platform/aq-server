use super::*;
use aq_delivery::{
    BranchDeletion, CheckProgress, Checks, ChecksState, GitHubAdapter, GitHubRepository,
    MergeMethod, MergeObservation, MergeOutcome, Mergeability, PullRequest, PullRequestState,
    QueueEntry, QueueWait, UnconfiguredGitHub,
    commands::{
        self, Delivery, DeliveryRuntime, DeliveryTarget, FrozenCommand, GitTarget, SocketGit,
    },
    github::{GitHubApiError, GitHubResult},
};
use aq_server::profiled_execution::{artifacts, started, stopped};
use common::{native_started, profiled::NOW};
use std::sync::atomic::Ordering;

const READ: i64 = NOW as i64;
const PR: &str = "https://forge.example/aq/repo/pull/42";

fn at(x: &Fixture, time: i64) {
    x.f.time.store(time, Ordering::SeqCst);
}

async fn started_fixture() -> (Fixture, aq_admission::started::Request) {
    let (f, request) = native_started::setup(true).await;
    let node = native_started::context(&f).await;
    started::record(&f.state, &node, &request).await.unwrap();
    let x = setup_graph(f).await;
    x.put_context(x.held(), alone(&task(x.held(), x.w(), "Work", "active")));
    (x, request)
}

async fn stop(x: &Fixture, request: &aq_admission::started::Request, time: i64) {
    at(x, time);
    let node = native_started::context(&x.f).await;
    stopped::record(&x.f.state, &node, &native_started::stop_request(request))
        .await
        .unwrap();
}

// The report's downstream readers only consume the outcome and receipt clock.
// Seed those fields on a real stopped attempt so these tests can move the
// result head without invoking the result capture or settlement pipelines.
async fn result(x: &Fixture, previous: Option<Uuid>, time: i64) -> Uuid {
    let pool = x.pool().await;
    let report = Uuid::new_v4();
    let artifact = Uuid::new_v4();
    let attempt = x.f.profiled.offer.binding.attempt_id;
    let project = x.f.selection.lineage.project_id;
    let bytes = report.to_string();
    artifacts::retain(
        &x.f.state,
        artifacts::Retain {
            artifact_id: artifact,
            project_id: project,
            owner: artifacts::OwnerKind::Outcome,
            artifact: common::profiled::artifact("work-fixture-outcome", bytes.as_bytes()),
            kind: aq_admission::ArtifactKind::Outcome,
            bytes: bytes.as_bytes(),
            retain_until_ms: (time + 60_000) as u64,
        },
    )
    .await
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("ALTER TABLE profiled_result_reports DISABLE TRIGGER profiled_result_insert_guard")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,supersedes,
                 report_bytes,report_digest,receipt_bytes,outcome_artifact_id)
                 SELECT $1,$2,$3,$4,$5,body,encode(sha256(body),'hex'),
                        convert_to(jsonb_build_object('recorded_at_ms',$6::bigint)::text,'UTF8'),$7
                 FROM (SELECT convert_to(jsonb_build_object('outcome','success')::text,'UTF8') AS body) fixture")
        .bind(report).bind(attempt).bind(x.f.node.node_id).bind(Uuid::new_v4())
        .bind(previous).bind(time).bind(artifact).execute(&mut *tx).await.unwrap();
    if previous.is_some() {
        sqlx::query("UPDATE profiled_result_heads SET report_id=$2 WHERE attempt_id=$1")
            .bind(attempt)
            .bind(report)
            .execute(&mut *tx)
            .await
            .unwrap();
    } else {
        sqlx::query("INSERT INTO profiled_result_heads(attempt_id,report_id) VALUES($1,$2)")
            .bind(attempt)
            .bind(report)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE profiled_result_reports ENABLE TRIGGER profiled_result_insert_guard")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    report
}

async fn delivery_source(x: &Fixture, report: Uuid) {
    sqlx::query(
        "INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head)
                VALUES($1,$2,$3,repeat('a',40))",
    )
    .bind(report)
    .bind(x.f.profiled.offer.binding.attempt_id)
    .bind(commands::task_branch(x.held()))
    .execute(&x.pool().await)
    .await
    .unwrap();
}

async fn pull_request(x: &Fixture) {
    sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,updated_at_ms)
                VALUES($1,42,$2,'open','unknown','pending',$3)")
        .bind(x.held()).bind(PR).bind(READ).execute(&x.pool().await).await.unwrap();
}

#[derive(Clone, Copy)]
enum Forge {
    Checks,
    Unavailable,
    Queue,
    BranchMissing,
}

impl Forge {
    fn pull(self) -> PullRequest {
        PullRequest {
            number: 42,
            head_sha: "a".repeat(40),
            base_branch: "main".into(),
            base_sha: "b".repeat(40),
            state: PullRequestState::Open,
            mergeability: Mergeability::Clean,
            url: if matches!(self, Self::BranchMissing) {
                "https://userinfo@forge.example/aq/repo/pull/42".into()
            } else {
                PR.into()
            },
        }
    }
}

#[async_trait::async_trait]
impl GitHubAdapter for Forge {
    async fn pull_request(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        if matches!(self, Self::Unavailable) {
            Err(GitHubApiError::Transport("forge unavailable".into()))
        } else {
            Ok(self.pull())
        }
    }

    async fn checks(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: Option<&[String]>,
    ) -> GitHubResult<Checks> {
        Ok(Checks {
            state: ChecksState::Pending,
            failed: vec![],
            required: vec![],
            pull_request: self.pull(),
            merge_queue: true,
            required_progress: Some(CheckProgress {
                passed: 8,
                total: 10,
                running: true,
            }),
        })
    }

    async fn merge(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: MergeMethod,
        _: &str,
        _: &str,
        _: QueueWait<'_>,
    ) -> GitHubResult<MergeOutcome> {
        Ok(MergeOutcome::Queued)
    }

    async fn queue_membership(
        &self,
        _: &GitHubRepository,
        _: &PullRequest,
    ) -> GitHubResult<Option<QueueEntry>> {
        Ok(matches!(self, Self::Queue).then_some(QueueEntry { position: Some(2) }))
    }

    async fn merge_observed(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: MergeMethod,
        _: &str,
        _: &str,
        _: QueueWait<'_>,
        observation: &mut MergeObservation,
    ) -> GitHubResult<MergeOutcome> {
        observation.pull = Some(self.pull());
        observation.queue_entry = Some(QueueEntry { position: Some(3) });
        Ok(MergeOutcome::Queued)
    }

    async fn branch_head(&self, _: &GitHubRepository, _: &str) -> GitHubResult<Option<String>> {
        Ok((!matches!(self, Self::BranchMissing)).then(|| self.pull().head_sha))
    }

    async fn open_or_find(
        &self,
        repo: &GitHubRepository,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> GitHubResult<PullRequest> {
        UnconfiguredGitHub
            .open_or_find(repo, head, base, title, body)
            .await
    }

    async fn close(&self, repo: &GitHubRepository, pr: u64) -> GitHubResult<PullRequest> {
        UnconfiguredGitHub.close(repo, pr).await
    }

    async fn delete_branch(
        &self,
        repo: &GitHubRepository,
        branch: &str,
    ) -> GitHubResult<BranchDeletion> {
        UnconfiguredGitHub.delete_branch(repo, branch).await
    }
}

fn delivery_target(x: &Fixture) -> DeliveryTarget {
    DeliveryTarget {
        git: GitTarget {
            repository_id: x.f.profiled.source.repository_id,
            binding_generation: 1,
        },
        github: GitHubRepository {
            owner: "aq".into(),
            name: "repo".into(),
        },
        default_branch: "main".into(),
    }
}

async fn forge(x: &Fixture, report: Uuid, stage: Forge, observed_at: i64) {
    let project = x.f.selection.lineage.project_id;
    let task = x.held();
    let command = match stage {
        Forge::Checks | Forge::Unavailable => "pull_request.await_checks",
        Forge::Queue | Forge::BranchMissing => "pull_request.merge",
    };
    let target = delivery_target(x);
    let head = stage.pull().head_sha;
    let request = json!({"project":project,"task":task,"pull_request":42,"result_head":head,
        "check_target":target,"deadline_at_ms":observed_at+1000,"longest_check_wait_ms":1000,
        "merge_target":target,"expected_head_sha":head,"method":"merge",
        "queued_since_ms":observed_at,"queue_deadline_at_ms":observed_at+1000,
        "result_ready":{"task_id":task,"project_id":project,
            "attempt_id":x.f.profiled.offer.binding.attempt_id,"result_id":report,"version":1}});
    let delivery = Delivery::new(
        Arc::new(SocketGit::new(x._dir.path().join("unused-git.sock"))),
        Arc::new(stage),
    );
    let pool = x.pool().await;
    let mut tx = pool.begin().await.unwrap();
    let receipt = commands::run_step(
        &pool,
        &mut tx,
        DeliveryRuntime {
            service: Some(&delivery),
            target: Some(&target),
        },
        FrozenCommand::new(Uuid::new_v4(), command, &request),
        observed_at,
    )
    .await
    .unwrap();
    assert!(receipt.is_none());
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn owner_reads_capture_delivery_checks_queue_branch_and_result_correction() {
    let (x, request) = started_fixture().await;
    assert!(x.work(x.held()).await.get("hold_observation").is_none());
    stop(&x, &request, READ + 10).await;
    at(&x, READ + 20);
    let capture = x.work(x.held()).await;
    let fact = &capture["hold_observation"];
    assert_eq!(fact["code"], "result_capture", "{capture}");
    assert_eq!(fact["implementation_finished_at_ms"], READ + 10);
    assert_eq!(fact["observed_at_ms"], READ + 10);
    assert!(fact.get("next_retry_at_ms").is_none());
    assert_eq!(capture["readiness"]["state"], "held");

    let report = result(&x, None, READ + 30).await;
    at(&x, READ + 40);
    assert!(x.work(x.held()).await.get("hold_observation").is_none());
    delivery_source(&x, report).await;
    let pending = x.work(x.held()).await;
    let fact = &pending["hold_observation"];
    assert_eq!(fact["code"], "delivery_pending", "{pending}");
    assert_eq!(fact["successful_result_id"], json!(report));
    assert_eq!(fact["observed_at_ms"], READ + 30);

    pull_request(&x).await;
    forge(&x, report, Forge::Checks, READ + 35).await;
    let checks = x.work(x.held()).await;
    let fact = &checks["hold_observation"];
    assert_eq!(fact["code"], "checks_running", "{checks}");
    assert_eq!(fact["blocker_owner"], "ci");
    assert_eq!(fact["freshness"], "current");
    assert_eq!(fact["checks"], json!({"passed":8,"total":10}));
    assert_eq!(fact["valid_until_ms"], READ + 1035);
    assert_eq!(fact["pr_url"], PR);
    assert_eq!(checks["readiness"], pending["readiness"]);

    let approval = playbook_approval(&x, 1).await;
    let gated = x.work(x.held()).await;
    assert_eq!(
        gated["hold_observation"]["code"], "owner_approval",
        "{gated}"
    );
    assert_eq!(gated["hold_observation"]["decision_id"], json!(approval));
    assert_eq!(gated["readiness"], checks["readiness"]);
    resolve_approval(&x, approval).await;

    let pool = x.pool().await;
    forge(&x, report, Forge::Unavailable, READ + 41).await;
    at(&x, READ + 42);
    let stale = x.work(x.held()).await;
    assert_eq!(stale["hold_observation"]["freshness"], "stale");
    assert_eq!(stale["hold_observation"]["observed_at_ms"], READ + 35);
    assert_eq!(stale["hold_observation"]["valid_until_ms"], READ + 1035);

    forge(&x, report, Forge::Queue, READ + 50).await;
    at(&x, READ + 60);
    let queue = x.work(x.held()).await;
    assert_eq!(queue["hold_observation"]["code"], "merge_queued");
    assert_eq!(queue["hold_observation"]["queue_position"], 3);
    assert_eq!(queue["hold_observation"]["checks"], fact["checks"]);
    at(&x, READ + 1050);
    let expired = x.work(x.held()).await;
    assert_eq!(expired["hold_observation"]["freshness"], "stale");
    assert_eq!(expired["hold_observation"]["observed_at_ms"], READ + 50);

    forge(&x, report, Forge::BranchMissing, READ + 1060).await;
    at(&x, READ + 1070);
    let branch = x.work(x.held()).await;
    assert_eq!(branch["hold_observation"]["code"], "branch_missing");
    assert!(branch["hold_observation"].get("pr_url").is_none());
    assert_eq!(branch["readiness"], pending["readiness"]);

    let corrected = result(&x, Some(report), READ + 1080).await;
    delivery_source(&x, corrected).await;
    at(&x, READ + 1090);
    let changed = x.work(x.held()).await;
    assert_eq!(changed["hold_observation"]["code"], "delivery_pending");
    assert_eq!(
        changed["hold_observation"]["successful_result_id"],
        json!(corrected)
    );

    let stored: (Uuid, bool) = sqlx::query_as("SELECT h.report_id,e.holds_task FROM profiled_result_heads h JOIN execution_attempts e USING(attempt_id) WHERE e.task_id=$1")
        .bind(x.held()).fetch_one(&pool).await.unwrap();
    assert_eq!(stored, (corrected, true));
    sqlx::query("ALTER TABLE work_delivery_observations RENAME TO unavailable_for_this_read")
        .execute(&pool)
        .await
        .unwrap();
    let older = x.work(x.held()).await;
    assert!(older.get("hold_observation").is_none());
    assert_eq!(older["readiness"], pending["readiness"]);
}

async fn playbook_approval(x: &Fixture, revision: i64) -> Uuid {
    let pool = x.pool().await;
    let (namespace, grant, operation) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let project = x.f.selection.lineage.project_id;
    let owner = x.f.actor;
    let intent = operation.to_string();
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest)
                 VALUES($1,1,$1::uuid::text,$2,$3,$4,repeat('a',64),repeat('b',64))")
        .bind(namespace).bind(x.w()).bind(project).bind(owner).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_grants(grant_id,namespace_id,generation,revision,owner_user_id,scope,expires_at_ms,payload_digest)
                 VALUES($1,$2,1,1,$3,'{}',$4,repeat('a',64))")
        .bind(grant).bind(namespace).bind(owner).bind(READ + 1000).execute(&pool).await.unwrap();
    let request = json!({"subject":{"id":x.held(),"revision":revision},
        "question":"Approve this transition?", "choices":["approved","rejected"],
        "responders":[format!("user:{owner}")],"expires_at_ms":READ+1000});
    sqlx::query(
        "INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,
                 command_name,subject_id,subject_revision,request,status,created_at_ms)
                 VALUES($1,$2,1,$3,'decision.request',$4,$5,$6,'running',$7)",
    )
    .bind(operation)
    .bind(namespace)
    .bind(&intent)
    .bind(x.held().to_string())
    .bind(revision)
    .bind(request)
    .bind(READ - 10)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO playbook_effects(namespace_id,generation,intent_id,run_id,command_name,request_digest,
                 command_fingerprint,input_digest,grant_id,grant_revision,operation_id,status,receipt,created_at_ms)
                 VALUES($1,1,$2,$2,'decision.request',repeat('a',64),repeat('a',64),repeat('a',64),
                 $3,1,$4,'accepted',$5,$6)")
        .bind(namespace).bind(&intent).bind(grant).bind(operation).bind(json!({"handle":operation}))
        .bind(READ - 10).execute(&pool).await.unwrap();
    operation
}

async fn resolve_approval(x: &Fixture, operation: Uuid) {
    sqlx::query("UPDATE playbook_host_operations SET status='approved',output='{}',completed_at_ms=$2 WHERE operation_id=$1")
        .bind(operation).bind(x.f.time.load(Ordering::SeqCst)).execute(&x.pool().await).await.unwrap();
}

#[tokio::test]
async fn owner_approval_precedes_dependency_and_other_roles_cannot_read() {
    let x = setup().await;
    let root = task(x.held(), x.w(), "Work", "active");
    let blocker = Uuid::new_v4();
    let dependency = task(blocker, x.w(), "Dependency", "active");
    x.put_context(x.held(), blocked_by(&root, &dependency));
    playbook_approval(&x, 2).await; // A gate for a different task revision.
    let work = x.work(x.held()).await;
    assert_eq!(
        work["hold_observation"]["code"], "task_dependency",
        "{work}"
    );
    assert_eq!(
        work["hold_observation"]["dependency_task_id"],
        json!(blocker)
    );

    let gate = playbook_approval(&x, 1).await;
    let work = x.work(x.held()).await;
    assert_eq!(work["hold_observation"]["code"], "owner_approval", "{work}");
    assert_eq!(work["hold_observation"]["decision_kind"], "playbook");
    assert_eq!(work["hold_observation"]["decision_id"], json!(gate));
    assert_eq!(work["hold_observation"]["observed_at_ms"], READ - 10);
    assert_eq!(work["readiness"]["blockers"][0]["id"], json!(blocker));

    let pool = x.pool().await;
    sqlx::query("INSERT INTO users(id,email,role,issuer,subject,created_at) VALUES(gen_random_uuid(),'viewer@localhost','viewer','dev','viewer@localhost',now())")
        .execute(&pool).await.unwrap();
    let response = x
        .app
        .clone()
        .oneshot(
            Request::get(format!(
                "/api/human/projects/{}/tasks/{}/work",
                x.f.selection.lineage.project_id,
                x.held(),
            ))
            .header("x-aq-dev-email", "viewer@localhost")
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    resolve_approval(&x, gate).await;
    let work = x.work(x.held()).await;
    assert_eq!(work["hold_observation"]["code"], "task_dependency");
    x.put_context(
        x.held(),
        blocked_by(&root, &task(blocker, x.w(), "Dependency", "completed")),
    );
    assert!(x.work(x.held()).await.get("hold_observation").is_none());
}

async fn predecessor(x: &Fixture, earlier: i64) -> Uuid {
    let pool = x.pool().await;
    let id = Uuid::new_v4();
    let current = x.f.profiled.offer.binding.attempt_id;
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,kind,state,holds_task)
                 SELECT $1,task_id,node_id,gen_random_uuid(),gen_random_uuid(),kind,state,false
                   FROM execution_attempts WHERE attempt_id=$2")
        .bind(id).bind(current).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO profiled_launches(attempt_id,decision_id,source_observation_id,launch_binding,
                launch_manifest,manifest_digest,execution_spec,execution_spec_digest,graph_task_observation,
                source_binding,offer_expires_at_ms)
                SELECT $1,decision_id,source_observation_id,launch_binding,launch_manifest,manifest_digest,
                execution_spec,execution_spec_digest,$3,source_binding,offer_expires_at_ms
                  FROM profiled_launches WHERE attempt_id=$2")
        .bind(id).bind(current).bind(json!({"native_offer":{"offered":{"clock":{"server_time_ms":earlier}}}}))
        .execute(&pool).await.unwrap();
    id
}

async fn replacement_pin(pool: &sqlx::PgPool, decision: Uuid, previous: Uuid) {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("ALTER TABLE intelligence_decisions DISABLE TRIGGER profiled_decision_guard")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE intelligence_decisions SET decision=decision || $2 WHERE decision_id=$1")
        .bind(decision)
        .bind(json!({"inputs":{"replacement":{"predecessor_attempt_id":previous}}}))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE intelligence_decisions ENABLE TRIGGER profiled_decision_guard")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn budget_hold(x: &Fixture, attempt: Uuid, time: i64) {
    sqlx::query("INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at)
                 VALUES(gen_random_uuid(),$1,(SELECT count(*) FROM execution_attempts WHERE task_id=$1),
                        $2,'stall_quarantined',$3,'Recovery requires review.',to_timestamp($4::bigint/1000.0))")
        .bind(x.held()).bind(x.f.selection.lineage.project_id).bind(attempt).bind(time)
        .execute(&x.pool().await).await.unwrap();
}

async fn reconciliation_check(x: &Fixture, predecessor: Uuid, next: i64) -> Uuid {
    let operation = Uuid::new_v4();
    let pool = x.pool().await;
    sqlx::query(
        "INSERT INTO dashboard_operations(operation_id,principal_id,kind,scope,request_digest,
                 disposition,response,created_at,updated_at)
                 SELECT $1,$2,'task.retry','{}','sha256:'||repeat('a',64),'pending',
                   jsonb_build_object('operation_id',$1::uuid::text,'scope','{}'::jsonb,
                     'request_digest','sha256:'||repeat('a',64),'disposition','pending'),
                   to_timestamp($3::bigint/1000.0),to_timestamp($3::bigint/1000.0)",
    )
    .bind(operation)
    .bind(x.f.actor)
    .bind(READ + 20)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO owner_task_retry_intents(operation_id,project_id,project_revision,
                 task_id,predecessor,request,next_check_at,wait_reason)
                 VALUES($1,$2,1,$3,$4,'{}',to_timestamp($5::bigint/1000.0),'replacement_effects_unreconciled')")
        .bind(operation).bind(x.f.selection.lineage.project_id).bind(x.held())
        .bind(predecessor).bind(next).execute(&pool).await.unwrap();
    operation
}

#[tokio::test]
async fn owner_reads_running_recovery_and_confirmed_stall_on_the_same_attempt() {
    let (x, request) = started_fixture().await;
    let pool = x.pool().await;
    let attempt = request.binding.attempt_id;
    replacement_pin(&pool, x.f.decision, Uuid::new_v4()).await;
    assert!(x.work(x.held()).await.get("hold_observation").is_none());
    let previous = predecessor(&x, READ - 100).await;
    replacement_pin(&pool, x.f.decision, previous).await;
    at(&x, READ + 10);
    let work = x.work(x.held()).await;
    let fact = &work["hold_observation"];
    assert_eq!(fact["code"], "recovery_running", "{work}");
    assert_eq!(fact["observed_at_ms"], READ);
    assert_eq!(fact["valid_until_ms"], READ + 1_000);
    assert_eq!(fact["recovery_session_id"], work["execution"]["session_id"]);
    assert!(fact.get("next_retry_at_ms").is_none());

    stop(&x, &request, READ + 20).await;
    let operation = reconciliation_check(&x, attempt, READ + 100).await;
    let work = x.work(x.held()).await;
    let capture = &work["hold_observation"];
    assert_eq!(capture["code"], "result_capture", "{work}");
    assert_eq!(capture["next_check_at_ms"], READ + 100);
    assert!(capture.get("next_retry_at_ms").is_none());

    sqlx::query(
        "UPDATE dashboard_operations SET disposition='rejected',
                 response=response || jsonb_build_object('disposition','rejected',
                     'reason','owner_retry_evidence_wait_expired'),
                 updated_at=to_timestamp($2::bigint/1000.0) WHERE operation_id=$1",
    )
    .bind(operation)
    .bind(READ + 25)
    .execute(&pool)
    .await
    .unwrap();
    at(&x, READ + 30);
    let work = x.work(x.held()).await;
    assert_eq!(
        work["hold_observation"]["code"], "recovery_stalled",
        "{work}"
    );
    assert_eq!(work["hold_observation"]["observed_at_ms"], READ + 25);
    assert_eq!(
        work["hold_observation"].get("next_retry_at_ms"),
        Some(&Value::Null)
    );
    assert_eq!(work["execution"]["attempt_id"], json!(attempt));
    assert_eq!(work["readiness"]["state"], "held");
}

async fn released_nonstart(x: &Fixture, offered: i64, released: i64) -> (Uuid, Uuid) {
    use aq_server::execution::{
        authority::hot::HotState,
        profiled::{Status, Stop},
    };
    let attempt = predecessor(x, offered).await;
    let mut hot = HotState::from_compat(&x.f.profiled).unwrap();
    hot.status = Status::Finished;
    hot.stop = Stop::NotStarted {
        receipt: common::profiled::artifact(&format!("aq.launch-closure/{attempt}"), b"nonstart"),
    };
    let pool = x.pool().await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("ALTER TABLE profiled_authority_hot DISABLE TRIGGER USER")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_authority_hot(attempt_id,state,record_revision,authority_revision,grant_revision)
                 VALUES($1,$2,1,1,0)")
        .bind(attempt).bind(json!(hot)).execute(&mut *tx).await.unwrap();
    sqlx::query("ALTER TABLE profiled_authority_hot ENABLE TRIGGER USER")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE profiled_replacement_releases DISABLE TRIGGER USER")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_replacement_releases(attempt_id,task_id,reason,stop_receipt_digest,
                 retained_source_receipt_digest,effect_reconciliation_receipt_digest,attempts_started,recorded_at_ms)
                 VALUES($1,$2,'failed_attempt_replacement',repeat('a',64),repeat('b',64),repeat('c',64),1,$3)")
        .bind(attempt).bind(x.held()).bind(released).execute(&mut *tx).await.unwrap();
    sqlx::query("ALTER TABLE profiled_replacement_releases ENABLE TRIGGER USER")
        .execute(&mut *tx)
        .await
        .unwrap();
    let session: Uuid =
        sqlx::query_scalar("SELECT session_id FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    (attempt, session)
}

/// P5: repeated nonstarts put no launch backoff on their task (that is the node's and
/// harness's); a budget hold still shows as a stalled recovery.
#[tokio::test]
async fn repeated_nonstarts_show_no_task_backoff_and_a_budget_hold_shows_stalled() {
    let x = setup().await;
    let pool = x.pool().await;
    let attempt = x.f.profiled.offer.binding.attempt_id;
    x.put_context(x.held(), alone(&task(x.held(), x.w(), "Work", "active")));
    // This fixture's original synthetic offer has no admitted hot authority.
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&pool)
        .await
        .unwrap();
    aq_role_settings::startup(&pool, READ).await.unwrap();
    released_nonstart(&x, READ - 300, READ - 250).await;
    let (latest, _) = released_nonstart(&x, READ - 200, READ - 100).await;
    let work = x.work(x.held()).await;
    assert!(work.get("hold_observation").is_none(), "{work}");
    assert!(
        !work["readiness"]["reasons"]
            .as_array()
            .is_some_and(|reasons| reasons.iter().any(|r| r["code"] == "launch_retry_backoff"))
    );

    budget_hold(&x, latest, READ + 30_000).await;
    at(&x, READ + 30_001);
    let stalled = x.work(x.held()).await;
    assert_eq!(
        stalled["hold_observation"]["code"], "recovery_stalled",
        "{stalled}"
    );
    assert_eq!(
        stalled["hold_observation"].get("next_retry_at_ms"),
        Some(&Value::Null)
    );

    // A different attempt holding the task fences the released attempt's stall.
    sqlx::query("UPDATE execution_attempts SET holds_task=true WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&pool)
        .await
        .unwrap();
    assert!(x.work(x.held()).await.get("hold_observation").is_none());
}

#[test]
fn pinned_work_observations_match_the_owner_contract() {
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../../protocol/human-graph/v1/schema.json"
    ))
    .unwrap();
    let examples: Value = serde_json::from_str(include_str!(
        "../../../../../protocol/human-graph/v1/examples/work-hold-observations.json"
    ))
    .unwrap();
    for (flow, steps) in examples.as_object().unwrap() {
        for example in steps.as_array().unwrap() {
            assert!(
                aq_agent_api::check(&schema, &schema, example),
                "{flow}: {example}"
            );
        }
    }
}

#[test]
fn pinned_awaiting_checks_list_reasons_match_the_schema() {
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../../protocol/human-graph/v1/schema.json"
    ))
    .unwrap();
    let fixtures: Value = serde_json::from_str(include_str!(
        "../../../../../protocol/human-graph/v1/examples/awaiting-checks.json"
    ))
    .unwrap();
    for fixture in fixtures.as_array().unwrap() {
        if !fixture["reason"].is_null() {
            assert!(
                aq_agent_api::check(
                    &schema,
                    &schema["components"]["schemas"]["HumanListReason"],
                    &fixture["reason"]
                ),
                "{fixture}"
            );
        }
    }
}

async fn assert_queued(x: &Fixture, expiry: Option<i64>) {
    for all in [true, false] {
        let rows = x.rows(all, "state=held").await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = &rows[0];
        assert_eq!(row["id"], json!(x.held()));
        assert_eq!(row["state"], "held");
        if let Some(until) = expiry {
            assert_eq!(
                row["reason"],
                json!({
                    "code":"merge_queued",
                    "valid_until_ms":until,
                    "label":"Waiting in the merge queue",
                    "ends_when":"Delivery continues when the pull request leaves the queue."
                }),
                "{row}"
            );
        } else {
            assert_ne!(row["reason"]["code"], "merge_queued", "{row}");
        }
    }
}

#[tokio::test]
async fn held_lists_only_show_current_queue_membership_and_exact_owner_requeues() {
    let (x, request) = started_fixture().await;
    x.put_mutual(&[(x.held(), task(x.held(), x.w(), "Work", "active"))]);
    stop(&x, &request, READ + 10).await;
    let report = result(&x, None, READ + 30).await;
    delivery_source(&x, report).await;
    pull_request(&x).await;
    forge(&x, report, Forge::Queue, READ + 50).await;
    at(&x, READ + 60);
    assert_queued(&x, Some(READ + 1050)).await;
    let approval = playbook_approval(&x, 1).await;
    assert_queued(&x, None).await;
    resolve_approval(&x, approval).await;
    forge(&x, report, Forge::Unavailable, READ + 65).await;
    at(&x, READ + 70);
    assert_queued(&x, None).await;
    forge(&x, report, Forge::Queue, READ + 75).await;
    at(&x, READ + 80);
    assert_queued(&x, Some(READ + 1075)).await;
    at(&x, READ + 1075);
    assert_queued(&x, None).await;

    let project = x.f.selection.lineage.project_id;
    let pool = x.pool().await;
    let mut db = pool.acquire().await.unwrap();
    at(&x, READ + 1100);
    commands::record_queue(
        &mut db,
        project,
        42,
        Some((&"b".repeat(40), None)),
        READ + 1100,
        120_000,
    )
    .await;
    assert_queued(&x, None).await;
    let head = "a".repeat(40);
    commands::record_queue(
        &mut db,
        project,
        42,
        Some((&head, None)),
        READ + 1100,
        120_000,
    )
    .await;
    assert_queued(&x, Some(READ + 181100)).await;
    let work = x.work(x.held()).await;
    assert_eq!(work["hold_observation"]["code"], "merge_queued", "{work}");
    assert_eq!(work["hold_observation"]["valid_until_ms"], READ + 181100);
    commands::record_queue(&mut db, project, 42, None, READ + 1110, 0).await;
    commands::record_queue(
        &mut db,
        project,
        42,
        Some((&head, None)),
        READ + 1105,
        120_000,
    )
    .await;
    at(&x, READ + 1120);
    assert_queued(&x, None).await;
    for (stage, time, expiry) in [
        (Forge::Queue, 1120, Some(READ + 181120)),
        (Forge::Checks, 1125, None),
        (Forge::Queue, 1130, Some(READ + 181130)),
    ] {
        let delivery = Delivery::new(
            Arc::new(SocketGit::new(x._dir.path().join("unused-git.sock"))),
            Arc::new(stage),
        );
        at(&x, READ + time);
        delivery
            .observe_held_queue(
                &mut db,
                project,
                &delivery_target(&x),
                &stage.pull(),
                READ + time,
                120_000,
            )
            .await;
        assert_queued(&x, expiry).await;
    }
    drop(db);
    let corrected = result(&x, Some(report), READ + 1140).await;
    delivery_source(&x, corrected).await;
    at(&x, READ + 1150);
    assert_queued(&x, None).await;
}

#[tokio::test]
async fn lists_classify_awaiting_checks_only_with_current_finished_result_evidence() {
    let (x, request) = started_fixture().await;
    x.put_mutual(&[(x.held(), task(x.held(), x.w(), "Work", "active"))]);
    stop(&x, &request, READ + 10).await;
    let report = result(&x, None, READ + 30).await;
    delivery_source(&x, report).await;
    pull_request(&x).await;
    at(&x, READ + 60);
    let pool = x.pool().await;
    for (label, update, expected) in [
        ("missing", "", false),
        ("pending", "", true),
        ("running", "", true),
        (
            "failed",
            "UPDATE delivery_pull_requests SET checks_state='failed'",
            false,
        ),
        (
            "closed",
            "UPDATE delivery_pull_requests SET state='closed'",
            false,
        ),
        (
            "stale",
            "UPDATE work_delivery_observations SET stale=true",
            false,
        ),
        (
            "expired",
            "UPDATE work_delivery_observations SET valid_until_ms=1",
            false,
        ),
    ] {
        sqlx::query("UPDATE delivery_pull_requests SET state='open',checks_state='pending'")
            .execute(&pool)
            .await
            .unwrap();
        if label != "missing" {
            forge(&x, report, Forge::Checks, READ + 50).await;
        }
        if !update.is_empty() {
            sqlx::query(update).execute(&pool).await.unwrap();
        }
        for all in [false, true] {
            let rows = x.rows(all, "state=held").await;
            assert_eq!(rows.len(), 1, "{label}: {rows:?}");
            assert_eq!(
                rows[0]["reason"]["code"] == "awaiting_checks",
                expected,
                "{label}: {rows:?}"
            );
            if expected {
                assert_eq!(rows[0]["reason"]["valid_until_ms"], READ + 1050);
            }
        }
    }
    forge(&x, report, Forge::Queue, READ + 55).await;
    assert_queued(&x, Some(READ + 1055)).await;
}
