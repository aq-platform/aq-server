//! `attempt.dispose_source_loss` and the worker's local source custody report, against real
//! PostgreSQL owners and the authenticated HTTP routes. The material-absent path records exactly
//! one disposition receipt and releases the claim, leaving the stop, the attempt and its
//! assignment unchanged; every material-present or unproven path refuses with a typed code and
//! writes nothing.
use crate::common;
use aq_server::profiled_execution::{source_custody, started, stopped};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use common::{
    native_started::{context, setup, stop_request},
    profiled::Fixture,
};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use tower::ServiceExt;
use uuid::Uuid;

struct Case {
    f: Fixture,
    attempt: Uuid,
    generation: u64,
    stop: String,
}

async fn stopped_attempt() -> Case {
    let (f, start) = setup(true).await;
    let auth = context(&f).await;
    started::record(&f.state, &auth, &start).await.unwrap();
    stopped::record(&f.state, &auth, &stop_request(&start))
        .await
        .unwrap();
    let stop: String = sqlx::query_scalar(
        "SELECT encode(sha256(receipt_bytes),'hex') FROM profiled_stopped_receipts WHERE attempt_id=$1",
    )
    .bind(start.binding.attempt_id)
    .fetch_one(&f.db.pool().await)
    .await
    .unwrap();
    Case {
        attempt: start.binding.attempt_id,
        generation: start.binding.assignment_generation,
        stop,
        f,
    }
}

async fn send(router: axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 32768).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// The worker's report, with its node credential.
async fn report(c: &Case, custody: &str, change: impl FnOnce(&mut Value)) -> (StatusCode, Value) {
    let mut body = json!({
        "schema_version": 1, "operation_id": Uuid::new_v4(), "boot_id": c.f.node.boot_id,
        "attempt_id": c.attempt, "assignment_generation": c.generation,
        "stop_receipt_digest": c.stop, "local_custody": custody,
        "observed_at_ms": c.f.time.load(Ordering::SeqCst),
    });
    change(&mut body);
    send(
        aq_server::build_worker_router(c.f.state.clone()),
        Request::post(source_custody::ROUTE)
            .header("authorization", format!("Bearer {}", c.f.credential))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

fn disposition(c: &Case) -> Value {
    json!({"operation_id": Uuid::new_v4(), "assignment_generation": c.generation,
        "stop_receipt_digest": c.stop, "reason": "worker lost the sandbox before any checkpoint"})
}

/// The owner's request on the owner route.
async fn dispose(c: &Case, body: &Value) -> (StatusCode, Value) {
    send(
        aq_server::build_admin_router(c.f.state.clone()),
        Request::post(format!(
            "/api/execution/attempts/{}/source-loss-disposition",
            c.attempt
        ))
        .header("content-type", "application/json")
        .header("x-aq-dev-email", "owner@localhost")
        .header("X-AQ-Request", "1")
        .body(Body::from(body.to_string()))
        .unwrap(),
    )
    .await
}

/// Everything the disposition must leave alone, and what it may add.
async fn snapshot(c: &Case) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'hot',(SELECT state FROM profiled_authority_hot WHERE attempt_id=$1),
            'revisions',(SELECT jsonb_build_array(record_revision,authority_revision,grant_revision) FROM profiled_authority_hot WHERE attempt_id=$1),
            'attempt',(SELECT jsonb_build_array(node_id,task_id,kind,state) FROM execution_attempts WHERE attempt_id=$1),
            'launch',(SELECT jsonb_build_array(launch_binding,execution_spec) FROM profiled_launches WHERE attempt_id=$1),
            'binding',(SELECT to_jsonb(b) FROM agent_launch_bindings b WHERE attempt_id=$1),
            'stop',(SELECT encode(sha256(receipt_bytes),'hex') FROM profiled_stopped_receipts WHERE attempt_id=$1))",
    )
    .bind(c.attempt)
    .fetch_one(&c.f.db.pool().await)
    .await
    .unwrap()
}
async fn written(c: &Case) -> (bool, i64) {
    sqlx::query_as(
        "SELECT (SELECT holds_task FROM execution_attempts WHERE attempt_id=$1),
                (SELECT count(*) FROM profiled_stopped_dispositions WHERE attempt_id=$1)",
    )
    .bind(c.attempt)
    .fetch_one(&c.f.db.pool().await)
    .await
    .unwrap()
}
async fn refused(c: &Case, body: &Value, code: &str) {
    let before = snapshot(c).await;
    let (status, refusal) = dispose(c, body).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(refusal["error"], code, "{refusal}");
    assert_eq!(written(c).await, (true, 0), "a refusal writes nothing");
    assert_eq!(snapshot(c).await, before);
}
/// Synthetic rows written with the storage guards bypassed.
async fn replica(c: &Case, sql: &str) {
    let pool = c.f.db.pool().await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(sql)
        .bind(c.attempt)
        .bind(c.f.node.node_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn material_absent_records_exactly_one_receipt_and_keeps_the_original_records() {
    let c = stopped_attempt().await;
    let (status, local) = report(&c, "absent", |_| {}).await;
    assert_eq!(status, StatusCode::OK, "{local}");
    assert_eq!(local["local_custody"], "absent");
    assert_eq!(local["node_id"], json!(c.f.node.node_id));
    let before = snapshot(&c).await;
    let request = disposition(&c);
    let (status, receipt) = dispose(&c, &request).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["attempt_id"], json!(c.attempt));
    assert_eq!(receipt["task_id"], json!(c.f.selection.lineage.task_id));
    assert_eq!(receipt["stop_receipt_digest"], c.stop);
    let evidence = &receipt["source_loss"];
    assert_eq!(evidence["kind"], "stopped_source_lost", "{receipt}");
    assert_eq!(evidence["assignment_generation"], json!(c.generation));
    assert_eq!(
        evidence["local_custody"]["operation_id"],
        local["operation_id"]
    );
    assert_eq!(
        evidence["local_custody"]["request_digest"],
        local["request_digest"]
    );
    assert_eq!(evidence["central_custody"]["aq_git"], "not_git_granted");
    assert_eq!(
        evidence["effects"]["id"],
        format!("aq.stopped-effects/{}", c.attempt)
    );

    // Exactly one receipt, committed with the released claim.
    assert_eq!(written(&c).await, (false, 1));
    let stored: Value =
        sqlx::query_scalar("SELECT receipt FROM profiled_stopped_dispositions WHERE attempt_id=$1")
            .bind(c.attempt)
            .fetch_one(&c.f.db.pool().await)
            .await
            .unwrap();
    assert_eq!(stored, receipt);
    // The stop, the attempt's hot and offer state, its assignment and its agent binding are
    // unchanged.
    assert_eq!(snapshot(&c).await, before);

    // An exact retry replays; nothing else records a second receipt.
    assert_eq!(
        dispose(&c, &request).await,
        (StatusCode::OK, receipt.clone())
    );
    let mut changed = request.clone();
    changed["reason"] = json!("another reason");
    let (status, refusal) = dispose(&c, &changed).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(refusal["error"], "source_loss_operation_conflict");
    let (status, refusal) = dispose(&c, &disposition(&c)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(refusal["error"], "source_loss_already_disposed");
    let abandon = aq_server::profiled_execution::disposition::Request {
        operation_id: request["operation_id"].as_str().unwrap().parse().unwrap(),
        reason: request["reason"].as_str().unwrap().into(),
    };
    let owner = c.f.state.store.find_user(c.f.actor).await.unwrap().unwrap();
    assert!(
        aq_server::profiled_execution::disposition::abandon(
            &c.f.state, &owner, c.attempt, &abandon
        )
        .await
        .is_err(),
        "abandon never replays a source-loss receipt as its own"
    );
    assert_eq!(written(&c).await, (false, 1));
}

#[tokio::test]
async fn material_present_takes_precedence_and_refuses_with_typed_codes() {
    let c = stopped_attempt().await;
    // No report from the enrolled worker yet.
    refused(&c, &disposition(&c), "source_loss_local_absence_unproven").await;

    // The worker still holds the source: recover it.
    let (status, local) = report(&c, "present", |_| {}).await;
    assert_eq!(status, StatusCode::OK, "{local}");
    refused(&c, &disposition(&c), "source_loss_local_custody_present").await;

    // A later absence report from the same worker supersedes it, but central material
    // still takes precedence over loss.
    c.f.time.fetch_add(1, Ordering::SeqCst);
    let (status, _) = report(&c, "absent", |_| {}).await;
    assert_eq!(status, StatusCode::OK);
    replica(&c, "INSERT INTO source_transfers(transfer_id,attempt_id,node_id,repository_id,artifact_id,import_operation_id,manifest,state)
        VALUES(gen_random_uuid(),$1,$2,gen_random_uuid(),gen_random_uuid(),gen_random_uuid(),'{}','import_pending')").await;
    refused(&c, &disposition(&c), "source_loss_transfer_in_flight").await;
    replica(
        &c,
        "UPDATE source_transfers SET state='retained' WHERE attempt_id=$1 AND node_id=$2",
    )
    .await;
    refused(&c, &disposition(&c), "source_loss_central_custody_present").await;
    replica(
        &c,
        "UPDATE source_transfers SET state='rejected' WHERE attempt_id=$1 AND node_id=$2",
    )
    .await;
    replica(&c, "UPDATE profiled_authority_hot SET state=jsonb_set(state,'{retention}',jsonb_build_object('kind','retained','receipt',state#>'{stop,receipt}')) WHERE attempt_id=$1 AND $2::uuid IS NOT NULL").await;
    refused(&c, &disposition(&c), "source_loss_source_retained").await;
}

#[tokio::test]
async fn the_disposition_is_keyed_to_the_assignment_stop_and_resolved_effects() {
    let c = stopped_attempt().await;
    let (status, _) = report(&c, "absent", |_| {}).await;
    assert_eq!(status, StatusCode::OK);
    let mut wrong = disposition(&c);
    wrong["assignment_generation"] = json!(c.generation + 1);
    refused(&c, &wrong, "source_loss_assignment_mismatch").await;
    let mut wrong = disposition(&c);
    wrong["stop_receipt_digest"] = json!("0".repeat(64));
    refused(&c, &wrong, "source_loss_stop_receipt_mismatch").await;

    // The absence report must be recent.
    c.f.time.fetch_add(
        aq_server::profiled_execution::disposition::source_loss::LOCAL_EVIDENCE_MAX_AGE_MS + 1,
        Ordering::SeqCst,
    );
    refused(&c, &disposition(&c), "source_loss_local_absence_stale").await;
    let (status, _) = report(&c, "absent", |_| {}).await;
    assert_eq!(status, StatusCode::OK);

    // An effect whose outcome is unknown is never declared reconciled.
    replica(&c, "INSERT INTO agent_graph_operations(operation_id,attempt_id,node_id,request,payload_digest,mapped,policy,status,phase,created_at_ms,retained_bytes)
        VALUES(gen_random_uuid(),$1,$2,'{}','x','{}','{}','{}','unknown',1,0)").await;
    refused(&c, &disposition(&c), "source_loss_effects_unresolved").await;
}

#[tokio::test]
async fn the_worker_report_is_authenticated_and_keyed_to_its_own_stopped_attempt() {
    let c = stopped_attempt().await;
    let count = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM profiled_stopped_source_custody")
            .fetch_one(&c.f.db.pool().await)
            .await
            .unwrap()
    };
    for (change, code) in [
        (
            json!({"stop_receipt_digest": "0".repeat(64)}),
            "source_custody_stop_receipt_mismatch",
        ),
        (
            json!({"assignment_generation": c.generation + 1}),
            "source_custody_assignment_mismatch",
        ),
        (
            json!({"boot_id": Uuid::new_v4()}),
            "source_custody_stale_boot",
        ),
        (
            json!({"attempt_id": Uuid::new_v4()}),
            "source_custody_unknown_attempt",
        ),
    ] {
        let (status, body) = report(&c, "absent", |b| {
            for (k, v) in change.as_object().unwrap() {
                b[k] = v.clone();
            }
        })
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], code, "{body}");
    }
    assert_eq!(count().await, 0, "a refusal writes nothing");

    // Without the node credential a well-formed report is not accepted.
    let unauthenticated = json!({
        "schema_version": 1, "operation_id": Uuid::new_v4(), "boot_id": c.f.node.boot_id,
        "attempt_id": c.attempt, "assignment_generation": c.generation,
        "stop_receipt_digest": c.stop, "local_custody": "absent",
        "observed_at_ms": c.f.time.load(Ordering::SeqCst),
    });
    let (status, _) = send(
        aq_server::build_worker_router(c.f.state.clone()),
        Request::post(source_custody::ROUTE)
            .header("content-type", "application/json")
            .body(Body::from(unauthenticated.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // An exact retry replays; the same operation with other bytes is refused.
    let operation = Uuid::new_v4();
    let (status, first) = report(&c, "absent", |b| b["operation_id"] = json!(operation)).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let observed = first["observed_at_ms"].clone();
    let (status, again) = report(&c, "absent", |b| {
        b["operation_id"] = json!(operation);
        b["observed_at_ms"] = observed.clone();
    })
    .await;
    assert_eq!((status, &again), (StatusCode::OK, &first));
    let (status, body) = report(&c, "present", |b| {
        b["operation_id"] = json!(operation);
        b["observed_at_ms"] = observed.clone();
    })
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "source_custody_operation_conflict");
    assert_eq!(count().await, 1);
}
