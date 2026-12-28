//! `worker.capabilities.refresh` queues a `capabilities_refresh_v1` receiver job
//! (`{kind, operation_id}`, the refresh's operation ID) for a node whose receiver
//! advertises that kind, as aq-worker's receiver helper
//! (`packaging/service/worker-install-config.py`, `capabilities_refresh`) runs it.
//! A receiver without the feature is sent nothing new. The receipt says which.
use super::{StatusCode, Uuid, Value, build_worker_router, call, common, json, receiver_poll};

const REFRESH: &str = "/api/worker-nodes/capabilities/refresh";
const KIND: &str = "capabilities_refresh_v1";
const OLD_FEATURES: &str = "held_slot_diagnosis_v1,slot_release_v1,slot_recover_archive_v1";
const FEATURES: &str =
    "held_slot_diagnosis_v1,slot_release_v1,slot_recover_archive_v1,capabilities_refresh_v1";

/// The node is online on a registered boot.
async fn online(f: &common::profiled::Fixture, pool: &sqlx::PgPool) -> Uuid {
    let (node, boot) = (f.node.node_id, Uuid::new_v4());
    sqlx::query(
        "INSERT INTO delegated_node_boots(node_id,boot_id,registration) VALUES($1,$2,'{}')
         ON CONFLICT(node_id) DO UPDATE SET boot_id=EXCLUDED.boot_id",
    )
    .bind(node)
    .bind(boot)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE nodes SET last_seen_at=$2 WHERE id=$1")
        .bind(node)
        .bind((f.state.clock)())
        .execute(pool)
        .await
        .unwrap();
    boot
}

async fn jobs(pool: &sqlx::PgPool, node: Uuid) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('id',id,'kind',kind,'status',status,'caller_kind',caller_kind)
         FROM worker_diagnostic_jobs WHERE node_id=$1 ORDER BY created_at_ms,id",
    )
    .bind(node)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn refresh(operation: Uuid, node: Uuid) -> Value {
    json!({"operation_id": operation, "node_id": node, "reason": "requirements fixed", "wait_ms": 0})
}

#[tokio::test]
async fn a_refresh_queues_the_job_for_a_receiver_that_advertises_it() {
    let (f, _, _source_dir) = common::source_exports::setup().await;
    let pool = f.db.pool().await;
    let node = f.node.node_id;
    let boot = online(&f, &pool).await;
    let admin = aq_server::build_admin_router(f.state.clone());
    let worker = build_worker_router(f.state.clone());
    let local = |body| receiver_poll(&worker, &f.credential, "local_diagnosis", FEATURES, body);
    assert_eq!(
        local(json!({})).await,
        (StatusCode::OK, json!({"operation_id": null}))
    );

    let operation = Uuid::new_v4();
    let (status, body) = call(&admin, REFRESH, Some(refresh(operation, node)), None, true).await;
    // The worker commits nothing within wait_ms 0; the job was queued before the wait.
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason_code"], "no_new_inventory", "{body}");
    assert_eq!(body["boot_id"], json!(boot));
    assert_eq!(
        body["receiver_job"],
        json!({"kind": KIND, "queued": true, "reason_code": null}),
        "{body}"
    );
    assert_eq!(
        jobs(&pool, node).await,
        vec![json!({"id": operation, "kind": KIND, "status": "queued", "caller_kind": "owner"})]
    );
    // The audit receipt keeps it; a retry replays it and queues nothing more.
    let receipt: Value = sqlx::query_scalar(
        "SELECT response FROM worker_capability_refreshes WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(receipt, body);
    let replay = call(&admin, REFRESH, Some(refresh(operation, node)), None, true).await;
    assert_eq!(replay, (status, body.clone()));
    assert_eq!(jobs(&pool, node).await.len(), 1);

    // The receiver is handed the job aq-worker's receiver runs: its kind and the
    // refresh's operation ID.
    let (status, job) = local(json!({})).await;
    assert_eq!(status, StatusCode::OK, "{job}");
    assert_eq!(
        job,
        json!({"operation_id": operation, "kind": KIND, "installer_sha256": null, "slot": null})
    );
    // Its answer once a polling slot reprobed closes the job.
    let report = json!({"ok": true, "phase": "capabilities_refresh",
        "details": {"admission_deferral": "environment_toolchain_missing_opt_aq_rust"}});
    assert_eq!(
        local(json!({"operation_id": operation, "report": report})).await,
        (StatusCode::OK, json!({"operation_id": null}))
    );
    let (kind, state, result): (String, String, Value) =
        sqlx::query_as("SELECT kind,status,result FROM worker_diagnostic_jobs WHERE id=$1")
            .bind(operation)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (kind.as_str(), state.as_str(), result),
        (KIND, "completed", report)
    );
}

#[tokio::test]
async fn a_receiver_without_the_feature_gets_no_new_job_and_the_refresh_goes_on() {
    let (f, _, _source_dir) = common::source_exports::setup().await;
    let pool = f.db.pool().await;
    let node = f.node.node_id;
    online(&f, &pool).await;
    let admin = aq_server::build_admin_router(f.state.clone());
    let worker = build_worker_router(f.state.clone());
    let poll = |features| {
        receiver_poll(
            &worker,
            &f.credential,
            "local_diagnosis",
            features,
            json!({}),
        )
    };
    assert_eq!(
        poll(OLD_FEATURES).await,
        (StatusCode::OK, json!({"operation_id": null}))
    );

    let operation = Uuid::new_v4();
    let (status, body) = call(&admin, REFRESH, Some(refresh(operation, node)), None, true).await;
    // The refresh answers as before: the worker reports on its own schedule.
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason_code"], "no_new_inventory", "{body}");
    assert_eq!(
        body["receiver_job"],
        json!({"kind": KIND, "queued": false, "reason_code": "receiver_unsupported"}),
        "{body}"
    );
    assert_eq!(jobs(&pool, node).await, Vec::<Value>::new());
    // Nothing new reaches the receiver.
    assert_eq!(
        poll(OLD_FEATURES).await,
        (StatusCode::OK, json!({"operation_id": null}))
    );

    // A node runs one worker check at a time: while another is queued, the
    // refresh does not queue its job and says so.
    assert_eq!(
        poll(FEATURES).await,
        (StatusCode::OK, json!({"operation_id": null}))
    );
    let check = Uuid::new_v4();
    let path = format!("/api/worker-diagnostics/{node}");
    let (status, queued) = call(
        &admin,
        &path,
        Some(json!({"operation_id": check})),
        None,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    let (_, body) = call(
        &admin,
        REFRESH,
        Some(refresh(Uuid::new_v4(), node)),
        None,
        true,
    )
    .await;
    assert_eq!(
        body["receiver_job"],
        json!({"kind": KIND, "queued": false, "reason_code": "worker_check_active"}),
        "{body}"
    );
    assert_eq!(jobs(&pool, node).await.len(), 1);
}
