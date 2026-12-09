/// The dispatch test in it_server exercises scope and receiver ownership. Here
/// the receiver must additionally prove its delivered report on a real phase result.
#[tokio::test]
async fn receipt_recovery_ack_requires_the_current_report_and_delivery_facts() {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let (f, report) = Box::pin(ready()).await;
    let env = &f.c.env.env;
    let pool = &env.pool;
    let id = Uuid::new_v4();
    let node = report.identity.node_id;
    let attempt = report.binding.attempt_id;
    let task: Uuid =
        sqlx::query_scalar("SELECT task_id FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO delivery_git_grants(attempt_id,repository_id,base,task_ref) VALUES($1,$2,$3,$4)")
        .bind(attempt).bind(Uuid::new_v4()).bind("1".repeat(40)).bind(format!("refs/heads/aq/{task}")).execute(pool).await.unwrap();
    let target = json!({"machine_id":"fixture","node_id":node,"boot_id":report.identity.boot_id,"slot":1,
        "expected_attempt_id":attempt,"expected_generation":report.binding.assignment_generation});
    sqlx::query("INSERT INTO worker_receipt_recoveries(operation_id,actor_id,project_id,node_id,target,reason,receiver_boot_id,requested_at_ms,expires_at_ms,dispatched_at_ms,receiver_id) VALUES($1,$2,$3,$4,$5,'Fixture dispatch',$6,1,60001,2,'local_diagnosis')")
        .bind(id).bind(Uuid::new_v4()).bind(f.c.env.lineage.project_id).bind(node).bind(target).bind(report.identity.boot_id).execute(pool).await.unwrap();
    let ack = json!({"operation_id":id,"report":{"ok":true,"phase":"receipt_recovery","details":{"status":"recovered","refusal":null,
        "replayed":{"stopped":false,"result":true,"outbox_kinds":["result"]},"release":{"state":"released","at_ms":null},
        "handoff":{"state":"delivered","report_id":report.report_id},"inventory_contract":"receipt-inventory-v2"}}});
    let app = aq_server::build_worker_router(env.state.clone());
    let send = |body: &Value| {
        app.clone().oneshot(
            Request::post("/v1/worker/diagnostics")
                .header("authorization", format!("Bearer {}", env.credential))
                .header("content-type", "application/json")
                .header("x-aq-receiver-id", "local_diagnosis")
                .header("x-aq-receiver-version", "2")
                .header("x-aq-receiver-features", "receipt_recovery_v1")
                .body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
        )
    };
    assert_eq!(send(&ack).await.unwrap().status(), StatusCode::CONFLICT);
    let auth = terminal::auth(&f).await;
    on_heap(|| results::record(&env.state, &auth, &report))
        .await
        .unwrap();
    let mut wrong = ack.clone();
    wrong["report"]["details"]["handoff"]["report_id"] = json!(Uuid::new_v4());
    assert_eq!(send(&wrong).await.unwrap().status(), StatusCode::CONFLICT);
    assert_eq!(send(&ack).await.unwrap().status(), StatusCode::OK);
    assert_eq!(send(&ack).await.unwrap().status(), StatusCode::OK);
    let saved: Value =
        sqlx::query_scalar("SELECT result FROM worker_receipt_recoveries WHERE operation_id=$1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(saved, ack["report"]);
}
