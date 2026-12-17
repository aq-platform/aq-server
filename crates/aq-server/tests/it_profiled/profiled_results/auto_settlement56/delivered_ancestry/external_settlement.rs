use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};

pub(super) fn request() -> Value {
    json!({"operation_id":Uuid::new_v4(),"published_head":MAIN,
        "reason":"The retained change shipped on main"})
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, Value) {
    let res = app.oneshot(request).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 262144).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn owner(f: &Fixture, path: String, body: &Value) -> (StatusCode, Value) {
    send(
        aq_server::build_admin_router(f.state.clone()),
        Request::post(path)
            .header("content-type", "application/json")
            .header("x-aq-dev-email", "owner@localhost")
            .header("x-aq-request", "1")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

pub(super) async fn settle(f: &Fixture, attempt: Uuid, body: &Value) -> (StatusCode, Value) {
    owner(
        f,
        format!("/api/execution/attempts/{attempt}/external-settlement"),
        body,
    )
    .await
}

async fn complete(env: &AutoEnv) -> (StatusCode, Value) {
    let task = env.f.selection.lineage.task_id;
    let project = env.f.selection.lineage.project_id;
    let revision = env.expected_version.to_string();
    let op = Uuid::new_v4();
    let action = json!({"operation_id":op,"kind":"task.complete","reason":"External delivery verified",
        "subject":{"type":"task","id":task,"revision":revision},
        "expected_versions":{"task":revision},
        "payload":{"operation_id":op,"project_id":project,"expected_version":revision}});
    owner(&env.f, "/api/v1/actions".into(), &action).await
}

async fn count(env: &AutoEnv) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM profiled_external_settlements WHERE report_id=$1")
        .bind(env.report.report_id)
        .fetch_one(&env.f.db.pool().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn indeterminate_release_then_task_complete_and_idempotent_replay() {
    let held = Box::pin(held(false)).await;
    held.history(intact());
    let env = &held.env;
    let attempt = env.report.binding.attempt_id;
    let (_, action) = complete(env).await;
    assert_eq!(action["data"]["reason"], "task_held_by_attempt", "{action}");

    let request = request();
    let (status, receipt) = settle(&env.f, attempt, &request).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["operation_id"], request["operation_id"]);
    assert_eq!(receipt["reason"], request["reason"]);
    assert_eq!(receipt["disposition"], "delivered_externally");
    assert_eq!(receipt["attempt_id"], json!(attempt));
    assert_eq!(receipt["report_id"], json!(env.report.report_id));
    assert_eq!(receipt["original_head"], env.checkpoint);
    assert_eq!(receipt["published_head"], MAIN);
    assert_eq!(receipt["actor_id"], json!(env.f.actor));
    assert_eq!(receipt["previous_publication"], "delivery_indeterminate");
    assert!(!env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    let reads = held.git.operations();
    assert_eq!(
        reads,
        [
            "contains",
            "capabilities",
            "diff.patch",
            "capabilities",
            "diff.patch"
        ]
    );

    let (status, action) = complete(env).await;
    assert_eq!(status, StatusCode::OK, "{action}");
    assert_eq!(action["data"]["disposition"], "confirmed", "{action}");
    let (status, replay) = settle(&env.f, attempt, &request).await;
    assert_eq!((status, replay), (StatusCode::OK, receipt));
    let mut changed = request;
    changed["reason"] = json!("A different reason");
    let (status, refusal) = settle(&env.f, attempt, &changed).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(refusal["error"], "operation_id_conflict", "{refusal}");
    assert_eq!(count(env).await, 1);
    assert_eq!(held.git.operations(), reads);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn rejects_a_head_outside_main_or_reverted_on_main() {
    let held = Box::pin(held(false)).await;
    let env = &held.env;
    let attempt = env.report.binding.attempt_id;
    held.history(mode_reverted());
    held.git.contains.store(false, Ordering::SeqCst);
    let (status, refusal) = settle(&env.f, attempt, &request()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(refusal["error"], observed::NOT_IN_MAIN, "{refusal}");
    held.git.contains.store(true, Ordering::SeqCst);
    let (status, refusal) = settle(&env.f, attempt, &request()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(refusal["error"], observed::REVERTED, "{refusal}");
    assert!(env.holds_task().await);
    assert_eq!(count(env).await, 0);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn rejects_running_and_finished_without_stop_proof() {
    use aq_server::profiled_execution::{started, stopped};
    let (f, start) = common::native_started::setup(true).await;
    let attempt = start.binding.attempt_id;
    let auth = context(&f).await;
    started::record(&f.state, &auth, &start).await.unwrap();
    let (status, refusal) = settle(&f, attempt, &request()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(refusal["error"], "attempt_not_finished");

    stopped::record(
        &f.state,
        &auth,
        &common::native_started::stop_request(&start),
    )
    .await
    .unwrap();
    let pool = f.db.pool().await;
    sqlx::query("ALTER TABLE profiled_stopped_receipts DISABLE TRIGGER profiled_stopped_immutable")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM profiled_stopped_receipts WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&pool)
        .await
        .unwrap();
    let (status, refusal) = settle(&f, attempt, &request()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(refusal["error"], "attempt_stop_proof_missing");
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT holds_task FROM execution_attempts WHERE attempt_id=$1"
        )
        .bind(attempt)
        .fetch_one(&pool)
        .await
        .unwrap()
    );
}

#[tokio::test]
async fn human_review_keeps_its_hold_and_task_stays_active() {
    let held = Box::pin(held(true)).await;
    let env = &held.env;
    let (status, refusal) = settle(&env.f, env.report.binding.attempt_id, &request()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(refusal["error"], "human_review_required");
    let (_, action) = complete(env).await;
    assert_eq!(action["data"]["reason"], "task_held_by_attempt", "{action}");
    assert!(env.holds_task().await);
    assert_eq!(count(env).await, 0);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    assert!(held.git.operations().is_empty());
}

#[tokio::test]
async fn pending_human_review_on_the_retained_result_keeps_its_hold() {
    let held = Box::pin(held(false)).await;
    held.history(intact());
    let env = &held.env;
    let pool = env.f.db.pool().await;
    let lineage = &env.f.selection.lineage;
    let subject = "d".repeat(64);
    sqlx::query(
        "INSERT INTO review_subjects(subject_digest,report_id,project_id,workspace_id,task_id,sealed_version,key_id,nonce,ciphertext)
         VALUES($1,$2,$3,$4,$5,1,'fixture',decode(repeat('00',12),'hex'),decode(repeat('00',16),'hex'))",
    )
    .bind(&subject)
    .bind(env.report.report_id)
    .bind(lineage.project_id)
    .bind(lineage.workspace_id)
    .bind(lineage.task_id)
    .execute(&pool)
    .await
    .unwrap();
    let decision = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO human_decision_requests(decision_id,requester_id,operation_id,request_digest,subject_digest,decision_revision,state,expires_at_ms,sealed_version,key_id,nonce,ciphertext)
         VALUES($1,$2,gen_random_uuid(),repeat('a',64),$3,1,'pending',$4,1,'fixture',
                decode(repeat('00',12),'hex'),decode(repeat('00',16),'hex'))",
    )
    .bind(decision)
    .bind(env.f.actor)
    .bind(&subject)
    .bind(NOW as i64 + 60_000)
    .execute(&pool)
    .await
    .unwrap();

    let (status, refusal) = settle(&env.f, env.report.binding.attempt_id, &request()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(refusal["error"], "human_review_required");
    let (_, action) = complete(env).await;
    assert_eq!(action["data"]["reason"], "task_held_by_attempt", "{action}");
    let state: String =
        sqlx::query_scalar("SELECT state FROM human_decision_requests WHERE decision_id=$1")
            .bind(decision)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "pending");
    assert!(env.holds_task().await);
    assert_eq!(count(env).await, 0);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    assert!(held.git.operations().is_empty());
}

#[tokio::test]
async fn pending_owner_checkpoint_keeps_its_hold() {
    let held = Box::pin(held(false)).await;
    let env = &held.env;
    let pool = env.f.db.pool().await;
    let attempt = env.report.binding.attempt_id;
    let decision = Uuid::new_v4();
    let lineage = &env.f.selection.lineage;
    sqlx::query(
        "INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,
         project_id,workspace_id,task_id,session,attempt_generation,question,question_digest,
         subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms)
         VALUES($1,$2,gen_random_uuid(),$3,$4,$5,$6,$7,1,'Approve this revision?',
                'fixture','1',1,'pending',$8,gen_random_uuid(),$9)",
    )
    .bind(decision)
    .bind(attempt)
    .bind(env.f.node.node_id)
    .bind(lineage.project_id)
    .bind(lineage.workspace_id)
    .bind(lineage.task_id)
    .bind(json!(env.report.binding.session))
    .bind(NOW as i64 + 60_000)
    .bind(NOW as i64)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO question_checkpoints(decision_id,report_id,report_revision,signoff)
         SELECT $1,report_id,report_revision,'explicit' FROM result_revision_pins WHERE report_id=$2")
        .bind(decision).bind(env.report.report_id).execute(&pool).await.unwrap();

    let (status, refusal) = settle(&env.f, attempt, &request()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(refusal["error"], "owner_checkpoint_pending");
    let state: String =
        sqlx::query_scalar("SELECT state FROM question_decisions WHERE decision_id=$1")
            .bind(decision)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "pending");
    assert!(env.holds_task().await);
    assert_eq!(count(env).await, 0);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    assert!(held.git.operations().is_empty());
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn supervisor_discovers_and_settles_unpublished_only_in_its_project() {
    let held = Box::pin(granted()).await;
    held.history(intact());
    let env = &held.env;
    let pool = env.f.db.pool().await;
    let project = env.f.selection.lineage.project_id;
    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
        SELECT $1,1,jsonb_set(binding,'{project_id}',to_jsonb($1::text)),validated_at_ms,binding_observation
        FROM project_execution_bindings WHERE project_id=$2")
        .bind(other).bind(project).execute(&pool).await.unwrap();
    let token = common::supervisor::supervisor_token(&env.f.state, &pool, Some(project)).await;
    let other_token = common::supervisor::supervisor_token(&env.f.state, &pool, Some(other)).await;
    let admin = aq_server::build_admin_router(env.f.state.clone());
    let router = aq_server::build_worker_router_with_owner_app(env.f.state.clone(), admin);
    let (status, discovery) = send(
        router.clone(),
        Request::get("/api/v1/commands")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{discovery}");
    assert!(
        discovery["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "attempt.settle_external"
                && c["grant"] == "attempt.settle_external")
    );

    let mut params = request();
    params["attempt_id"] = json!(env.report.binding.attempt_id);
    let (status, refused) = common::supervisor::supervised(
        &router,
        &other_token,
        "attempt.settle_external",
        params.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert!(env.holds_task().await);
    assert!(held.git.operations().is_empty());
    let (status, receipt) =
        common::supervisor::supervised(&router, &token, "attempt.settle_external", params).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(
        receipt["previous_publication"], "not_published",
        "{receipt}"
    );
    assert_ne!(receipt["actor_id"], json!(env.f.actor));
    assert_eq!(receipt["owner_id"], json!(env.f.actor));
    assert!(!env.holds_task().await);
    assert_eq!(count(env).await, 1);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn published_legacy_result_with_verified_pr_completes_and_replays() {
    let held = Box::pin(held(false)).await;
    let env = &held.env;
    env.delivery("published").await;
    let source = admitted(env).await;
    let pool = env.f.db.pool().await;
    let attempt = env.report.binding.attempt_id;
    let task = env.f.selection.lineage.task_id;
    let target = json!({"git":{"repository_id":source.repository_id,
        "binding_generation":source.repository_binding_generation},
        "github":{"owner":"test","name":"repo"},"default_branch":"main"});
    sqlx::query("INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,attempt_id,result_id,pull_request,target,target_ref,expected_head_sha,merge_sha,observed_at_ms)
        VALUES($1,$2,$3,$4,$5,678,$6,'refs/heads/main',$7,$8,$9)")
        .bind(Uuid::new_v4()).bind(source.project_id).bind(task).bind(attempt)
        .bind(env.report.report_id).bind(target).bind(&held.head).bind(MAIN).bind(NOW as i64)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','policy',1)")
        .bind(env.report.report_id).bind(task).execute(&pool).await.unwrap();
    let params = request();
    let (status, receipt) = settle(&env.f, attempt, &params).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["previous_publication"], "published");
    assert_eq!(receipt["delivery_decision"], "completed");
    assert!(!env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(settle(&env.f, attempt, &params).await, (status, receipt));
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert!(held.git.operations().is_empty());
    let original: Value = sqlx::query_scalar(
        "SELECT original_hold FROM delivery_merge_resolutions WHERE result_id=$1",
    )
    .bind(env.report.report_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(original["reason"], "policy");
    assert_eq!(
        original["native_settlement"]["reason"],
        "delivery_indeterminate"
    );
}
