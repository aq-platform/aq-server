//! Owner worker checks are listed, bounded and cancellable, so a check no
//! receiver takes or answers no longer blocks `worker.slot.release`.
use super::held_slot::{report_hold, report_hold_on};
use super::{StatusCode, Uuid, Value, build_worker_router, call, common, json, receiver_poll};
use crate::common::supervisor::{supervised, supervisor_token};
use aq_manual_sessions::worker_checks::{NO_PROGRESS_MS, PROGRESS_WINDOW_MS};

const RELEASE_FEATURES: &str = "held_slot_diagnosis_v1,slot_release_v1";

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

async fn job(pool: &sqlx::PgPool, id: Uuid) -> Value {
    sqlx::query_scalar("SELECT to_jsonb(j) FROM worker_diagnostic_jobs j WHERE id=$1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn closure(pool: &sqlx::PgPool, id: Uuid) -> Value {
    sqlx::query_scalar("SELECT to_jsonb(c) FROM worker_check_closures c WHERE operation_id=$1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Makes `id` look idle since `ms` ago.
async fn idle_for(pool: &sqlx::PgPool, id: Uuid, ms: i64) {
    sqlx::query("UPDATE worker_diagnostic_jobs SET created_at_ms=$2,updated_at_ms=$2 WHERE id=$1")
        .bind(id)
        .bind(now_ms() - ms)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_check_left_queued_is_listed_and_once_cancelled_the_release_is_admitted() {
    let (f, _, _source_dir) = common::source_exports::setup().await;
    let pool = f.db.pool().await;
    let node = f.node.node_id;
    let boot = report_hold(&pool, node, 3).await;
    let admin = aq_server::build_admin_router(f.state.clone());
    let worker = aq_server::build_worker_router_with_owner_app(f.state.clone(), admin.clone());
    let global = supervisor_token(&f.state, &pool, None).await;
    let run = |command, body| supervised(&worker, &global, command, body);
    let local = |body| {
        receiver_poll(
            &worker,
            &f.credential,
            "local_diagnosis",
            RELEASE_FEATURES,
            body,
        )
    };

    // The owner queues a sandbox startup check (the default kind). The node's
    // local receiver does not run it, so it is never delivered.
    let stuck = Uuid::new_v4();
    let path = format!("/api/worker-diagnostics/{node}");
    assert_eq!(
        call(
            &admin,
            &path,
            Some(json!({"operation_id":stuck})),
            None,
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        local(json!({})).await,
        (StatusCode::OK, json!({"operation_id":null}))
    );

    // The release is refused while it is queued: the reported failure.
    let release = Uuid::new_v4();
    let order = json!({"operation_id":release,"node_id":node,"kind":"slot_release_v1","slot":3});
    let (status, refusal) = run("worker.slot.release", order.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert!(
        refusal
            .to_string()
            .contains("A worker check is already queued or running"),
        "{refusal}"
    );
    assert!(
        refusal.to_string().contains("manual_session_refused"),
        "{refusal}"
    );

    // The global supervisor sees which check blocks the node.
    let (status, list) = run("worker.check.list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let checks = list["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 1, "{list}");
    let check = &checks[0];
    assert_eq!(check["operation_id"], json!(stuck));
    assert_eq!(check["kind"], "sandbox_startup_v1");
    assert_eq!(check["state"], "queued");
    assert_eq!(check["node_id"], json!(node));
    assert_eq!(check["boot_id"], json!(boot));
    assert_eq!(check["slot"], Value::Null);
    assert_eq!(check["requested_by"]["actor_id"], json!(f.actor));
    assert_eq!(check["requested_by"]["caller_kind"], "owner");
    assert!(check["age_ms"].as_i64().unwrap() >= 0);
    assert_eq!(check["expiry_due"], Value::Null);
    assert_eq!(check["progressing"], false);
    assert_eq!(list["no_progress_ms"], json!(NO_PROGRESS_MS));
    // And so does platform.diagnostics.
    let (status, diagnostics) = run("platform.diagnostics", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{diagnostics}");
    let active = &diagnostics["worker_checks"]["active"];
    assert_eq!(active[0]["operation_id"], json!(stuck), "{diagnostics}");
    assert_eq!(active[0]["state"], "queued");

    // Cancel with a reason; a replay answers the same receipt.
    let cancel = json!({"operation_id":stuck,"reason":"never delivered: no receiver runs it"});
    let (status, receipt) = run("worker.check.cancel", cancel.clone()).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["outcome"], "cancelled");
    assert_eq!(receipt["reason_code"], "cancelled");
    assert_eq!(receipt["previous_status"], "queued");
    assert_eq!(receipt["caller_kind"], "global_supervisor");
    assert_eq!(receipt["node_id"], json!(node));
    assert_eq!(
        run("worker.check.cancel", cancel).await,
        (StatusCode::OK, receipt.clone())
    );
    let other = json!({"operation_id":stuck,"reason":"another reason"});
    assert_eq!(
        run("worker.check.cancel", other).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(closure(&pool, stuck).await, receipt);
    assert_eq!(job(&pool, stuck).await["status"], "cancelled");
    let (_, list) = run("worker.check.list", json!({})).await;
    assert_eq!(list["checks"], json!([]));
    assert_eq!(list["recent_closures"][0], receipt);

    // The same release operation is now admitted and reaches the worker.
    assert_eq!(
        run("worker.slot.release", order.clone()).await.0,
        StatusCode::OK
    );
    assert_eq!(run("worker.slot.release", order).await.0, StatusCode::OK);
    let (status, dispatched) = local(json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (&dispatched["operation_id"], &dispatched["slot"]),
        (&json!(release), &json!(3))
    );
    let done = json!({"operation_id":release,"report":{"ok":true,"phase":"slot_release"}});
    assert_eq!(local(done).await.0, StatusCode::OK);
    assert_eq!(job(&pool, release).await["status"], "completed");
    // A late receipt for the cancelled check is refused like an unknown one.
    let late = json!({"operation_id":stuck,"report":{"ok":true}});
    assert_eq!(
        call(
            &worker,
            "/v1/worker/diagnostics",
            Some(late),
            Some(&f.credential),
            false
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    // A finished or unknown check cannot be cancelled.
    let finished = json!({"operation_id":release,"reason":"too late"});
    assert_eq!(
        run("worker.check.cancel", finished).await.0,
        StatusCode::CONFLICT
    );
    let unknown = json!({"operation_id":Uuid::new_v4(),"reason":"unknown"});
    assert_eq!(
        run("worker.check.cancel", unknown).await.0,
        StatusCode::NOT_FOUND
    );
    // A project supervisor cannot cancel worker checks.
    let project = supervisor_token(&f.state, &pool, Some(f.selection.lineage.project_id)).await;
    let cancel = json!({"operation_id":Uuid::new_v4(),"reason":"no"});
    assert_ne!(
        supervised(&worker, &project, "worker.check.cancel", cancel)
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn stalled_and_rebooted_checks_expire_with_receipts() {
    let (f, _, _source_dir) = common::source_exports::setup().await;
    let pool = f.db.pool().await;
    let node = f.node.node_id;
    report_hold(&pool, node, 3).await;
    let admin = aq_server::build_admin_router(f.state.clone());
    let worker = build_worker_router(f.state.clone());
    let path = format!("/api/worker-diagnostics/{node}");
    let request = |body| call(&admin, &path, Some(body), None, true);

    // A queued check past its deadline expires when the next check is requested.
    let stalled = Uuid::new_v4();
    assert_eq!(
        request(json!({"operation_id":stalled})).await.0,
        StatusCode::OK
    );
    idle_for(&pool, stalled, NO_PROGRESS_MS - 60_000).await;
    let blocked = Uuid::new_v4();
    assert_eq!(
        request(json!({"operation_id":blocked})).await.0,
        StatusCode::CONFLICT
    );
    idle_for(&pool, stalled, NO_PROGRESS_MS + 1).await;
    let next = Uuid::new_v4();
    assert_eq!(
        request(json!({"operation_id":next})).await.0,
        StatusCode::OK
    );
    let receipt = closure(&pool, stalled).await;
    assert_eq!(
        (
            &receipt["outcome"],
            &receipt["reason_code"],
            &receipt["caller_kind"]
        ),
        (&json!("expired"), &json!("no_progress"), &json!("server"))
    );
    assert_eq!(receipt["previous_status"], "queued");
    assert!(receipt["actor_id"].is_null() && receipt["reason"].is_null());
    let expired = job(&pool, stalled).await;
    assert_eq!(expired["status"], "expired");
    assert_eq!(
        expired["result"],
        json!({"ok":false,"phase":"expired","error":"no_progress"})
    );

    // A claimed check whose boot is gone expires on the node's next poll.
    let hosted = |body| receiver_poll(&worker, &f.credential, "hosted", "sandbox_startup_v1", body);
    assert_eq!(hosted(json!({})).await.1["operation_id"], json!(next));
    assert_eq!(job(&pool, next).await["status"], "running");
    sqlx::query("UPDATE delegated_node_boots SET boot_id=$2 WHERE node_id=$1")
        .bind(node)
        .bind(Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        hosted(json!({})).await,
        (StatusCode::OK, json!({"operation_id":null}))
    );
    let receipt = closure(&pool, next).await;
    assert_eq!(
        (
            &receipt["outcome"],
            &receipt["reason_code"],
            &receipt["previous_status"]
        ),
        (&json!("expired"), &json!("boot_gone"), &json!("running"))
    );
    assert_eq!(receipt["receiver_id"], "hosted");
    // Its late receipt is refused.
    let late = json!({"operation_id":next,"report":{"ok":true}});
    assert_eq!(hosted(late).await.0, StatusCode::NOT_FOUND);

    // The server's sweep expires a stalled check with no request or poll.
    let swept = Uuid::new_v4();
    assert_eq!(
        request(json!({"operation_id":swept})).await.0,
        StatusCode::OK
    );
    idle_for(&pool, swept, NO_PROGRESS_MS + 1).await;
    assert_eq!(
        aq_manual_sessions::worker_checks::sweep(&pool, now_ms())
            .await
            .unwrap(),
        1
    );
    assert_eq!(closure(&pool, swept).await["reason_code"], "no_progress");
    assert_eq!(
        aq_manual_sessions::worker_checks::sweep(&pool, now_ms())
            .await
            .unwrap(),
        0
    );
    // Cancelling an expired check answers its expiry receipt.
    let (status, replay) = call(
        &admin,
        &format!("/api/worker-checks/{swept}/cancel"),
        Some(json!({"reason":"already gone"})),
        None,
        true,
    )
    .await;
    assert_eq!(
        (status, replay),
        (StatusCode::OK, closure(&pool, swept).await)
    );
}

#[tokio::test]
async fn cancel_refuses_a_progressing_check_and_release_refuses_a_slot_holding_a_task() {
    let (f, _, _source_dir) = common::source_exports::setup().await;
    let pool = f.db.pool().await;
    let node = f.node.node_id;
    let admin = aq_server::build_admin_router(f.state.clone());
    let worker = build_worker_router(f.state.clone());
    let path = format!("/api/worker-diagnostics/{node}");
    let hosted = |body| receiver_poll(&worker, &f.credential, "hosted", "sandbox_startup_v1", body);
    let cancel = |id: Uuid| {
        let admin = admin.clone();
        async move {
            let path = format!("/api/worker-checks/{id}/cancel");
            let body = json!({"reason":"operator cleanup"});
            call(&admin, &path, Some(body), None, true).await
        }
    };

    let running = Uuid::new_v4();
    assert_eq!(
        call(
            &admin,
            &path,
            Some(json!({"operation_id":running})),
            None,
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(hosted(json!({})).await.1["operation_id"], json!(running));
    // Claimed and its receiver still polls: progressing.
    let (status, refusal) = cancel(running).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert!(refusal.to_string().contains("progressing"), "{refusal}");
    assert_eq!(job(&pool, running).await["status"], "running");
    // Once its receiver goes quiet, it can be cancelled.
    sqlx::query("UPDATE worker_diagnostic_receivers SET seen_at_ms=$2 WHERE node_id=$1")
        .bind(node)
        .bind(now_ms() - PROGRESS_WINDOW_MS - 1)
        .execute(&pool)
        .await
        .unwrap();
    let (status, receipt) = cancel(running).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(
        (
            &receipt["outcome"],
            &receipt["previous_status"],
            &receipt["caller_kind"]
        ),
        (&json!("cancelled"), &json!("running"), &json!("owner"))
    );
    assert_eq!(receipt["actor_id"], json!(f.actor));

    // A slot whose attempt still holds its task is never released: the
    // fixture's attempt holds its task on this node.
    let (attempt, slot): (Uuid, Option<i32>) = sqlx::query_as(
        "SELECT a.attempt_id,s.slot FROM execution_attempts a
         LEFT JOIN execution_attempt_slots s USING(attempt_id)
         WHERE a.node_id=$1 AND a.holds_task LIMIT 1",
    )
    .bind(node)
    .fetch_one(&pool)
    .await
    .unwrap();
    let slot = match slot {
        Some(slot) => slot,
        None => {
            sqlx::query(
                "INSERT INTO execution_attempt_slots(attempt_id,node_id,slot) VALUES($1,$2,2)",
            )
            .bind(attempt)
            .bind(node)
            .execute(&pool)
            .await
            .unwrap();
            2
        }
    };
    // The attempt's own boot reports the hold, so the attempt may still run.
    let launched: String = sqlx::query_scalar(
        "SELECT launch_binding#>>'{session,boot_id}' FROM profiled_launches WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&pool)
    .await
    .unwrap();
    report_hold_on(&pool, node, launched.parse().unwrap(), slot as u32).await;
    let order = json!({"operation_id":Uuid::new_v4(),"kind":"slot_release_v1","slot":slot});
    let (status, refusal) = call(&admin, &path, Some(order), None, true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert!(refusal.to_string().contains("holds its task"), "{refusal}");
    // A newer boot reports the hold: the attempt cannot have outlived the
    // reboot, so the release is admitted (it is how the stop is proven).
    report_hold(&pool, node, slot as u32).await;
    let order = json!({"operation_id":Uuid::new_v4(),"kind":"slot_release_v1","slot":slot});
    let (status, body) = call(&admin, &path, Some(order), None, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
