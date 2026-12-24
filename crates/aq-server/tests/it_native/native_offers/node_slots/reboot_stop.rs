//! Task fce6744f: an attempt cancelled on boot A whose node rebooted to boot B
//! stayed `cancelling` with stop `running` for good. Boot A never reports
//! again, `attempt.abandon` was refused and the task was held behind
//! `verify_stop`. A newer boot that no longer holds the slot, after the slot
//! was released, now proves the stop (`profiled_execution::reboot_stop`); the
//! stopped-attempt settlement then settles effects and source, so the task is
//! retried or `attempt.abandon` is accepted. Until then every surface names
//! the exact missing evidence and the command that supplies it.
use super::*;
use aq_server::profiled_execution::{
    reboot_stop::{self, Outcome},
    stopped_settlement::{self, Settlement},
};

/// A granted, Started attempt on slot 1 that its owner cancelled.
async fn cancelled(c: &mut Case) -> aq_admission::started::Request {
    super::super::holds::owner_actions(c).await;
    set_max_agents(c, 2).await;
    register(c, 2, None).await;
    let offer = offered(c, 1).await;
    let start = super::super::lost::running_started(c, &offer).await;
    aq_server::profiled_execution::cancellation::cancel(
        &c.env.env.state,
        start.binding.attempt_id,
        Uuid::new_v4(),
        "Cancel the attempt before its node reboots",
    )
    .await
    .unwrap();
    let hot = authority_state(c, start.binding.attempt_id).await;
    assert_eq!(
        (&hot["status"], &hot["stop"]["kind"]),
        (&json!("cancelling"), &json!("running"))
    );
    start
}

fn now(c: &Case) -> u64 {
    (c.env.env.state.clock)().timestamp_millis() as u64
}

/// A machine slot report of `boot` holding `held`, received at `at`.
async fn report(c: &Case, boot: Uuid, at: u64, held: impl IntoIterator<Item = u32>) {
    let node = c.env.env.node;
    aq_swarm::machine::record(
        &c.env.env.pool,
        node,
        &machine_report(node, boot, at, held),
        at,
    )
    .await
    .unwrap();
}

async fn missing(c: &Case, attempt: Uuid) -> aq_machine_control::lost::reboot::Gap {
    match reboot_stop::prove(&c.env.env.state, attempt).await.unwrap() {
        Outcome::Missing(gap) => gap,
        other => panic!("expected a missing-evidence gap, got {other:?}"),
    }
}

async fn show(c: &Case, attempt: Uuid) -> Value {
    let app = aq_server::build_admin_router(c.env.env.state.clone());
    let path = format!("/api/execution/attempts/{attempt}");
    let (status, view) = common::selection::call(&app, &path, None, "owner@localhost").await;
    assert_eq!(status, axum::http::StatusCode::OK, "{view}");
    view
}

async fn abandon(c: &Case, attempt: Uuid) -> (axum::http::StatusCode, String) {
    let response = aq_server::build_admin_router(c.env.env.state.clone())
        .oneshot(
            axum::http::Request::post(format!("/api/execution/attempts/{attempt}/disposition"))
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"operation_id": Uuid::new_v4(), "reason": "node rebooted"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// `worker.slot.release` through the owner route and the newer boot's
/// diagnostic receiver, as the global supervisor's command runs it. The route
/// binds the order to the hold in a report that is fresh on the wall clock,
/// while proofs read the case clock, which may run behind or ahead of it. The
/// hold report is received on the wall clock but observed after every earlier
/// report, so it replaces them. The case clock (fixed by `prepare_request`) is
/// then fixed just after it, so the caller's next report replaces it and is
/// fresh for the proof.
async fn operator_release(c: &mut Case, boot: Uuid, slot: u32) -> Uuid {
    let node = c.env.env.node;
    let wall = chrono::Utc::now().timestamp_millis() as u64;
    let observed = wall.max(now(c)) + 1;
    aq_swarm::machine::record(
        &c.env.env.pool,
        node,
        &machine_report(node, boot, observed, [slot]),
        wall,
    )
    .await
    .unwrap();
    let admin = aq_server::build_admin_router(c.env.env.state.clone());
    let id = Uuid::new_v4();
    let order = json!({"operation_id": id, "kind": "slot_release_v1", "slot": slot});
    let (status, body) = common::selection::call(
        &admin,
        &format!("/api/worker-diagnostics/{node}"),
        Some(order),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    let worker = aq_server::build_worker_router(c.env.env.state.clone());
    let credential = c.env.env.credential.clone();
    let poll = |body: Value| {
        let (worker, credential) = (worker.clone(), credential.clone());
        async move {
            let response = worker
                .oneshot(
                    axum::http::Request::post("/v1/worker/diagnostics")
                        .header("authorization", format!("Bearer {credential}"))
                        .header("content-type", "application/json")
                        .header("x-aq-receiver-id", "local_diagnosis")
                        .header("x-aq-receiver-version", "2")
                        .header("x-aq-receiver-features", "slot_release_v1")
                        .body(axum::body::Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(status, axum::http::StatusCode::OK, "{bytes:?}");
            serde_json::from_slice::<Value>(&bytes).unwrap()
        }
    };
    let job = poll(json!({})).await;
    assert_eq!(
        (&job["operation_id"], &job["kind"]),
        (&json!(id), &json!("slot_release_v1")),
        "{job}"
    );
    poll(json!({"version": 1, "operation_id": id,
        "report": {"ok": true, "phase": "slot_release"}}))
    .await;
    let done: (String, Value) =
        sqlx::query_as("SELECT status,result FROM worker_diagnostic_jobs WHERE id=$1")
            .bind(id)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(done.0, "completed");
    let at = now(c).max(observed + 1) as i64;
    c.env.env.state.clock =
        std::sync::Arc::new(move || chrono::DateTime::from_timestamp_millis(at).unwrap());
    id
}

#[tokio::test]
async fn a_reboot_and_an_operator_slot_release_prove_the_stop_and_the_task_is_retried() {
    let mut c = setup().await;
    let start = cancelled(&mut c).await;
    let attempt = start.binding.attempt_id;
    let old_boot = c.request.identity.boot_id;

    // Still the attempt's own boot: only that worker can prove its stop.
    report(&c, old_boot, now(&c), []).await;
    let gap = missing(&c, attempt).await;
    assert_eq!(gap.missing, "newer_boot_missing", "{gap:?}");
    assert_eq!(gap.command["name"], "worker.hold_diagnosis.request");
    assert_eq!(gap.command["target"]["boot_id"], json!(old_boot));

    // The node reboots; the newer boot still holds the slot (local recovery).
    let new_boot = Uuid::new_v4();
    register(&c, 2, Some(new_boot)).await;
    report(&c, new_boot, now(&c), [1]).await;
    let gap = missing(&c, attempt).await;
    assert_eq!(gap.missing, "slot_reported_held", "{gap:?}");
    assert_eq!(gap.owner, "global_supervisor");
    assert_eq!(
        gap.command,
        json!({"name": "worker.slot.release", "node_id": c.env.env.node,
            "kind": "slot_release_v1", "slot": 1})
    );
    // attempt.show and attempt.abandon's refusal name the same evidence.
    let view = show(&c, attempt).await;
    assert_eq!(
        view["stop_evidence"]["missing"], "slot_reported_held",
        "{view}"
    );
    assert_eq!(
        view["stop_evidence"]["command"]["name"],
        "worker.slot.release"
    );
    let (status, refusal) = abandon(&c, attempt).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{refusal}");
    assert!(
        refusal.contains("stop_not_proven: missing slot_reported_held"),
        "{refusal}"
    );
    assert!(refusal.contains("worker.slot.release"), "{refusal}");

    // The global supervisor releases the slot; the newer boot reports it free.
    let release = operator_release(&mut c, new_boot, 1).await;
    report(&c, new_boot, now(&c), []).await;
    let proven = reboot_stop::prove(&c.env.env.state, attempt).await.unwrap();
    let Outcome::Recorded { receipt_digest } = proven else {
        panic!("the reboot stop was not recorded: {proven:?}");
    };
    // A replay records nothing more.
    assert_eq!(
        reboot_stop::prove(&c.env.env.state, attempt).await.unwrap(),
        Outcome::NotApplicable
    );
    let hot = authority_state(&c, attempt).await;
    assert_eq!(hot["status"], "finished", "{hot}");
    assert_eq!(
        hot["stop"],
        json!({"kind": "stopped", "receipt": {"id": format!("aq.lost-attempt-release/{attempt}"),
            "version": "1", "digest": receipt_digest}})
    );
    // The stop proof cites the old boot, the new boot and the release.
    let (kind, reason, charged, proof): (String, String, bool, Value) = sqlx::query_as(
        "SELECT proof_kind,reason,charged,proof FROM lost_attempt_releases WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(
        (kind.as_str(), reason.as_str(), charged),
        ("reboot_slot_release", "lost_after_reboot", false)
    );
    assert_eq!(proof["old_boot_id"], json!(old_boot), "{proof}");
    assert_eq!(proof["new_boot_id"], json!(new_boot), "{proof}");
    assert_eq!(proof["release"]["by"], "worker.slot.release", "{proof}");
    assert_eq!(proof["release"]["operation_id"], json!(release), "{proof}");
    assert_eq!(proof["release"]["boot_id"], json!(new_boot), "{proof}");
    // The proven stop frees the slot's compute.
    assert_stored_release(&c).await;

    // Effects and source settle from what AQ holds: no checkpoint was
    // retained, so the attempt's verified input export is its source.
    assert_eq!(
        stopped_settlement::settle(&c.env.env.state, attempt)
            .await
            .unwrap(),
        Settlement::Settled
    );
    let view = show(&c, attempt).await;
    assert_eq!(view["effects"]["kind"], "quiescent", "{view}");
    assert_eq!(view["retention"]["kind"], "retained", "{view}");
    assert_eq!(view["replacement"]["blockers"], json!([]), "{view}");
    assert!(view.get("stop_evidence").is_none(), "{view}");
    let settled = &view["stopped_settlement"];
    assert_eq!(settled["trigger"], "slot_freed", "{view}");
    assert_eq!(settled["effects_disposition"], "reconciled", "{view}");
    assert_eq!(settled["source_disposition"], "input_export", "{view}");
    assert_eq!(settled["evidence"]["slot"]["reason"], "worker_boot_changed");

    // The task's successor is admitted from the retained source.
    let (status, body) = super::super::holds::retry(&c, Uuid::new_v4(), None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
}

#[tokio::test]
async fn abandonment_names_the_missing_release_then_proves_the_stop_itself() {
    let mut c = setup().await;
    let start = cancelled(&mut c).await;
    let attempt = start.binding.attempt_id;
    let new_boot = Uuid::new_v4();
    register(&c, 2, Some(new_boot)).await;
    let pool = &c.env.env.pool;

    // No fresh report from the newer boot yet.
    let gap = missing(&c, attempt).await;
    assert_eq!(gap.missing, "fresh_slot_report_missing", "{gap:?}");

    // The newer boot reports the slot free, but nothing released it.
    report(&c, new_boot, now(&c), []).await;
    let gap = missing(&c, attempt).await;
    assert_eq!(gap.missing, "slot_release_missing", "{gap:?}");
    assert_eq!(gap.command["name"], "worker.hold_diagnosis.request");
    let (status, refusal) = abandon(&c, attempt).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{refusal}");
    assert!(
        refusal.contains("missing slot_release_missing"),
        "{refusal}"
    );
    assert!(
        refusal.contains("worker.hold_diagnosis.request"),
        "{refusal}"
    );

    // A release order the old boot completed proves nothing about the reboot.
    let actor: Uuid = sqlx::query_scalar("SELECT id FROM users ORDER BY id LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap();
    let insert_release = |boot: Uuid| {
        sqlx::query(
            "INSERT INTO worker_diagnostic_jobs(id,node_id,actor_id,kind,slot,status,created_at_ms,
                updated_at_ms,result,receiver_id,slot_release_target)
             VALUES($1,$2,$3,'slot_release_v1',1,'completed',$4,$4,$5,'local_diagnosis',$6)",
        )
        .bind(Uuid::new_v4())
        .bind(c.env.env.node)
        .bind(actor)
        .bind(now(&c) as i64)
        .bind(json!({"ok": true, "phase": "slot_release"}))
        .bind(json!({"boot_id": boot, "since_ms": 1, "code": "local_recovery"}))
        .execute(pool)
    };
    insert_release(c.request.identity.boot_id).await.unwrap();
    assert_eq!(missing(&c, attempt).await.missing, "slot_release_missing");

    // The newer boot's completed release: attempt.abandon proves the stop
    // first and is then accepted, citing the server's stop receipt.
    insert_release(new_boot).await.unwrap();
    let (status, receipt) = abandon(&c, attempt).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{receipt}");
    let receipt: Value = serde_json::from_str(&receipt).unwrap();
    let hot = authority_state(&c, attempt).await;
    assert_eq!(hot["stop"]["kind"], "stopped", "{hot}");
    assert_eq!(
        receipt["stop_receipt_digest"],
        hot["stop"]["receipt"]["digest"]
    );
    assert_eq!(receipt["disposition"], "abandoned");
    let holds: bool =
        sqlx::query_scalar("SELECT holds_task FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(!holds, "the abandoned attempt no longer holds its task");
}
