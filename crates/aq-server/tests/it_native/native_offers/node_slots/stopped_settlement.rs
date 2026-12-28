//! A stopped attempt whose worker freed its slot without reporting a result is
//! settled by the server (`profiled_execution::stopped_settlement`): effects
//! reach a terminal disposition and its source is retained, so `task.retry`
//! replaces it without `attempt.abandon`. Before, it stayed `effects_unknown`
//! and `source_not_retained` for good, and held-slot diagnosis could only say
//! `slot_not_reported_held`.
use super::*;
use aq_server::profiled_execution::stopped_settlement::{self, Settlement};
use aq_worker_protocol::{
    AttemptRef, CentralRetentionReceipt, ObjectAlgorithm, ObjectId, SourceBinding, SourceRole,
    TransferManifest,
};
use common::supervisor::{supervised, supervisor_token};

/// A granted, Started and then Stopped attempt on slot 1 that reported no result.
pub(super) async fn stopped(c: &mut Case) -> aq_admission::started::Request {
    super::super::holds::owner_actions(c).await;
    set_max_agents(c, 2).await;
    register(c, 2, None).await;
    let offer = offered(c, 1).await;
    let start = super::super::lost::running_started(c, &offer).await;
    aq_server::profiled_execution::stopped::record(
        &c.env.env.state,
        &auth(c).await,
        &common::native_started::stop_request(&start),
    )
    .await
    .unwrap();
    start
}

async fn report_slots(c: &Case, at: u64, held: impl IntoIterator<Item = u32>) {
    report_slots_from(c, c.request.identity.boot_id, at, at, held).await;
}

/// Slot 1 reported held by `code` at `at`.
async fn report_code(c: &Case, at: u64, code: &str) {
    let mut report = machine_report(c.env.env.node, c.request.identity.boot_id, at, [1]);
    report.slot_availability.as_mut().unwrap().unavailable[0].code = code.into();
    aq_swarm::machine::record(&c.env.env.pool, c.env.env.node, &report, at)
        .await
        .unwrap();
}

/// The Setting `global.stall_limits.report_overdue_secs`.
async fn report_overdue_secs(c: &Case, seconds: u64) {
    sqlx::query(
        "INSERT INTO stall_settings(singleton,value)
         VALUES(true,jsonb_build_object('harness_silence_secs',3600,'replacement_ceiling',1,'report_overdue_secs',$1::bigint))
         ON CONFLICT(singleton) DO UPDATE SET value=EXCLUDED.value",
    )
    .bind(seconds as i64)
    .execute(&c.env.env.pool)
    .await
    .unwrap();
}

fn at(c: &Case, ms: u64) -> aq_server::AppState {
    let mut state = c.env.env.state.clone();
    state.clock =
        std::sync::Arc::new(move || chrono::DateTime::from_timestamp_millis(ms as i64).unwrap());
    state
}

/// A machine slot report of `boot`, observed at `at` and received at `received`.
async fn report_slots_from(
    c: &Case,
    boot: Uuid,
    at: u64,
    received: u64,
    held: impl IntoIterator<Item = u32>,
) {
    let node = c.env.env.node;
    aq_swarm::machine::record(
        &c.env.env.pool,
        node,
        &machine_report(node, boot, at, held),
        received,
    )
    .await
    .unwrap();
}

/// The worker restarts under `boot`: the node's current registration moves to
/// the new boot, as `register_slots` stores it. This fixture's attempts have no
/// phase proposal, so `register_slots` itself cannot carry a stopped attempt
/// across a boot change here (`compute_stop_locked`, and the SQL
/// `native_incarnation_guard` fence); production attempts always have one. The
/// stored registration is therefore rewritten directly, with the guard bypassed
/// for this one transaction, and kept coherent (identity, request, digest).
async fn restart(c: &Case, boot: Uuid) {
    let node = c.env.env.node;
    let pool = &c.env.env.pool;
    let mut state: Value = sqlx::query_scalar("SELECT state FROM execution_nodes WHERE node_id=$1")
        .bind(node)
        .fetch_one(pool)
        .await
        .unwrap();
    let mut request: aq_admission::transport::Register =
        serde_json::from_value(state["native"]["request"].clone()).unwrap();
    request.identity.boot_id = boot;
    let digest = aq_server::profiled_execution::registration::semantic_digest(&request).unwrap();
    state["identity"] = serde_json::to_value(&request.identity).unwrap();
    state["native"]["request"] = serde_json::to_value(&request).unwrap();
    state["native"]["semantic_digest"] = serde_json::to_value(&digest).unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let changed = sqlx::query("UPDATE execution_nodes SET state=$2 WHERE node_id=$1")
        .bind(node)
        .bind(&state)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(changed.rows_affected(), 1);
    tx.commit().await.unwrap();
}

async fn show(c: &Case, attempt: Uuid) -> Value {
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let now = (c.env.env.state.clock)().timestamp_millis() as u64;
    aq_profiled_state::replacement_sql::inspect(&mut conn, attempt, now)
        .await
        .unwrap()
        .unwrap()
}

fn blockers(view: &Value) -> Vec<String> {
    serde_json::from_value(view["replacement"]["blockers"].clone()).unwrap()
}

async fn abandoned(c: &Case, attempt: Uuid) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_stopped_dispositions WHERE attempt_id=$1)",
    )
    .bind(attempt)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap()
}

/// The owner's task.retry replaces the settled attempt: confirmed, and the
/// predecessor's claim is released through B4 rather than abandoned.
pub(super) async fn retried(c: &Case, attempt: Uuid) {
    let task = c.env.lineage.task_id;
    let now = (c.env.env.state.clock)().timestamp_millis() as u64;
    let assessed =
        aq_server::profiled_execution::replacement::assess_task(&c.env.env.state, task, now)
            .await
            .unwrap();
    assert_eq!(
        assessed.replacement().map(|r| r.predecessor),
        Some(attempt),
        "{assessed:?}"
    );
    let (status, body) = super::super::holds::retry(c, Uuid::new_v4(), None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert!(
        !abandoned(c, attempt).await,
        "task.retry needs no abandonment"
    );
}

#[tokio::test]
async fn a_freed_slot_settles_the_stopped_attempt_within_one_pass_and_retry_replaces_it() {
    let mut c = setup().await;
    let start = stopped(&mut c).await;
    let attempt = start.binding.attempt_id;
    let state = c.env.env.state.clone();
    let before = show(&c, attempt).await;
    assert_eq!(before["effects"]["kind"], "unknown", "{before}");
    let held = blockers(&before);
    for blocker in ["effects_unknown", "source_not_retained"] {
        assert!(held.contains(&blocker.to_owned()), "{before}");
    }

    // While the worker still reports the slot held, its result may still come.
    let now = (state.clock)().timestamp_millis() as u64;
    report_slots(&c, now - 1, [1]).await;
    assert_eq!(
        stopped_settlement::settle(&state, attempt).await.unwrap(),
        Settlement::Partial
    );
    let pending = show(&c, attempt).await;
    assert_eq!(pending["effects"]["kind"], "quiescent");
    assert_eq!(pending["retention"]["kind"], "pending");
    assert_eq!(
        pending["stopped_settlement"]["source_disposition"],
        "worker_source_pending"
    );
    assert_eq!(
        pending["stopped_settlement"]["evidence"]["source"]["next_action"]["command"],
        "aq-worker reconcile-native"
    );
    assert_eq!(
        pending["stopped_settlement"]["evidence"]["effects"]["graph_operations"],
        0
    );

    // The worker frees the slot: one pass of the reconcile sweep settles it.
    report_slots(&c, now, []).await;
    let progress = stopped_settlement::Sweep::default()
        .tick(&state)
        .await
        .unwrap();
    assert_eq!(
        (progress.inspected, progress.closed),
        (1, 1),
        "{progress:?}"
    );
    let view = show(&c, attempt).await;
    assert_eq!(view["effects"]["kind"], "quiescent", "{view}");
    assert!(
        view["effects"]["receipt"]["id"]
            .as_str()
            .unwrap()
            .starts_with(stopped_settlement::EFFECTS_RECONCILED),
        "{view}"
    );
    assert_eq!(view["retention"]["kind"], "retained", "{view}");
    assert_eq!(blockers(&view), Vec::<String>::new(), "{view}");
    let settled = &view["stopped_settlement"];
    assert_eq!(settled["trigger"], "slot_freed", "{view}");
    assert_eq!(settled["effects_disposition"], "reconciled", "{view}");
    // No checkpoint was pushed: the source disposition says what was kept and why.
    assert_eq!(settled["source_disposition"], "input_export", "{view}");
    assert_eq!(
        settled["evidence"]["source"]["reason"],
        "no_checkpoint_retained"
    );
    assert_eq!(settled["evidence"]["slot"]["reason"], "slot_reported_free");
    // A second pass changes nothing.
    assert_eq!(
        stopped_settlement::settle(&state, attempt).await.unwrap(),
        Settlement::Unchanged
    );

    // The freed slot's diagnosis names the evidence and the next action.
    hold_diagnosis_names_the_settlement(&c, &start).await;

    retried(&c, attempt).await;
}

/// worker.hold_diagnosis.request on the freed slot: still `unavailable` with
/// `slot_not_reported_held`, now with the attempt's evidence and next action.
async fn hold_diagnosis_names_the_settlement(c: &Case, start: &aq_admission::started::Request) {
    let state = &c.env.env.state;
    let pool = &c.env.env.pool;
    let (node, boot) = (c.env.env.node, c.request.identity.boot_id);
    sqlx::query("UPDATE nodes SET machine_key='freed-slot-laptop',slot=1 WHERE id=$1")
        .bind(node)
        .execute(pool)
        .await
        .unwrap();
    // Held-slot diagnosis reads slot reports on the wall clock.
    let wall = chrono::Utc::now().timestamp_millis() as u64;
    report_slots(c, wall, []).await;
    let worker = aq_server::build_worker_router(state.clone());
    let token = supervisor_token(state, pool, None).await;
    let target = json!({"machine_id":"freed-slot-laptop","node_id":node,"boot_id":boot,"slot":1,
        "expected_attempt_id":start.binding.attempt_id,
        "expected_generation":start.binding.assignment_generation});
    let (status, body) = supervised(
        &worker,
        &token,
        "worker.hold_diagnosis.request",
        json!({"operation_id":Uuid::new_v4(),"target":target}),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["status"], "unavailable", "{body}");
    assert_eq!(body["reason"], "slot_not_reported_held", "{body}");
    let evidence = &body["attempt_evidence"];
    assert_eq!(
        evidence["attempt_id"],
        json!(start.binding.attempt_id),
        "{body}"
    );
    assert_eq!(evidence["stop"], "stopped", "{body}");
    assert_eq!(evidence["result_reported"], false, "{body}");
    assert_eq!(evidence["effects"], "quiescent", "{body}");
    assert_eq!(
        evidence["stopped_settlement"]["trigger"], "slot_freed",
        "{body}"
    );
    assert_eq!(evidence["next_action"]["code"], "task.retry", "{body}");
}

#[tokio::test]
async fn a_freed_slot_before_settlement_names_the_server_settlement_as_next_action() {
    let mut c = setup().await;
    let start = stopped(&mut c).await;
    let state = &c.env.env.state;
    let pool = &c.env.env.pool;
    let (node, boot) = (c.env.env.node, c.request.identity.boot_id);
    sqlx::query("UPDATE nodes SET machine_key='freed-slot-desktop',slot=1 WHERE id=$1")
        .bind(node)
        .execute(pool)
        .await
        .unwrap();
    let wall = chrono::Utc::now().timestamp_millis() as u64;
    report_slots(&c, wall, []).await;
    let worker = aq_server::build_worker_router(state.clone());
    let token = supervisor_token(state, pool, None).await;
    let target = json!({"machine_id":"freed-slot-desktop","node_id":node,"boot_id":boot,"slot":1,
        "expected_attempt_id":start.binding.attempt_id,
        "expected_generation":start.binding.assignment_generation});
    let (status, body) = supervised(
        &worker,
        &token,
        "worker.hold_diagnosis.request",
        json!({"operation_id":Uuid::new_v4(),"target":target}),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["reason"], "slot_not_reported_held", "{body}");
    let evidence = &body["attempt_evidence"];
    assert_eq!(evidence["effects"], "unknown", "{body}");
    assert!(evidence["stopped_at_ms"].is_i64(), "{body}");
    assert!(evidence["stopped_settlement"].is_null(), "{body}");
    assert_eq!(
        evidence["next_action"]["code"], "await_server_settlement",
        "{body}"
    );
}

#[tokio::test]
async fn a_checkpoint_retained_before_the_slot_was_freed_is_the_attempts_source() {
    let mut c = setup().await;
    let start = stopped(&mut c).await;
    let attempt = start.binding.attempt_id;
    let state = c.env.env.state.clone();
    let pool = &c.env.env.pool;
    // The worker pushed a checkpoint (a confirmed aq-git import) before it freed the slot.
    let spec: sqlx::types::Json<aq_admission::execution_spec::ProfiledExecutionSpec> =
        sqlx::query_scalar("SELECT execution_spec FROM profiled_launches WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(pool)
            .await
            .unwrap();
    let source = &spec.0.source;
    let aq_admission::SessionIdentity::Remote { session_id, .. } = start.binding.session else {
        unreachable!()
    };
    let object = |hex| ObjectId {
        algorithm: ObjectAlgorithm::Sha1,
        hex,
    };
    let manifest = TransferManifest {
        transfer_id: Uuid::new_v4(),
        role: SourceRole::Checkpoint,
        checkpoint: object("b".repeat(40)),
        attempt: AttemptRef {
            attempt_id: attempt,
            session_id,
            generation: start.binding.assignment_generation,
        },
        resolved_spec_digest: start.binding.execution_spec_digest.as_str().into(),
        source: SourceBinding {
            repository_id: source.repository_id,
            binding_generation: source.repository_binding_generation,
            logical_identity: "fixture".into(),
            base: object(source.resolved_object.hex.clone()),
        },
        artifact_id: Uuid::new_v4(),
        manifest_digest: "c".repeat(64),
        bundle_digest: None,
        manifest_bytes: 1,
        bundle_bytes: 0,
    };
    let receipt = CentralRetentionReceipt {
        receipt_id: Uuid::new_v4(),
        transfer_id: manifest.transfer_id,
        repository_id: source.repository_id,
        binding_generation: source.repository_binding_generation,
        source: manifest.checkpoint.clone(),
        retention_handle: manifest.artifact_id,
        manifest_digest: "d".repeat(64),
    };
    let ack = json!({
        "receiver_installation_id": Uuid::new_v4(), "repository_id": receipt.repository_id,
        "binding_generation": receipt.binding_generation, "transfer_id": manifest.artifact_id,
        "retention_handle": manifest.artifact_id, "manifest_digest": receipt.manifest_digest,
        "source": receipt.source, "retention_state": "active", "historical": false,
    });
    sqlx::query("INSERT INTO source_transfers(transfer_id,attempt_id,node_id,repository_id,artifact_id,import_operation_id,manifest,state,receipt,central_receipt) VALUES($1,$2,$3,$4,$5,$6,$7,'retained',$8,$9)")
        .bind(manifest.transfer_id).bind(attempt).bind(c.env.env.node).bind(receipt.repository_id)
        .bind(manifest.artifact_id).bind(receipt.receipt_id).bind(json!(manifest)).bind(json!(receipt)).bind(ack)
        .execute(pool).await.unwrap();

    let now = (state.clock)().timestamp_millis() as u64;
    report_slots(&c, now, []).await;
    assert_eq!(
        stopped_settlement::settle(&state, attempt).await.unwrap(),
        Settlement::Settled
    );
    let view = show(&c, attempt).await;
    assert_eq!(
        view["retention"]["receipt"]["id"],
        json!(format!("aq.git-import-receipt/{}", receipt.receipt_id)),
        "{view}"
    );
    let settled = &view["stopped_settlement"];
    assert_eq!(
        settled["source_disposition"], "checkpoint_retained",
        "{view}"
    );
    assert_eq!(
        settled["evidence"]["source"]["checkpoint"]["hex"],
        "b".repeat(40)
    );
    assert_eq!(blockers(&view), Vec::<String>::new(), "{view}");
}

#[tokio::test]
async fn a_launch_refused_for_a_required_service_settles_as_a_closed_launch_and_is_retried() {
    let mut c = setup().await;
    let start = stopped(&mut c).await;
    let attempt = start.binding.attempt_id;
    let state = c.env.env.state.clone();
    // The worker's Started evidence: the required PostgreSQL service was unavailable.
    let evidence = json!({"workspace_required": true, "backend": "docker_local", "services": [
        {"service": "postgres", "status": "unavailable", "reason": "required_service_unavailable",
         "detail": "required PostgreSQL service was unavailable"}]});
    sqlx::query("INSERT INTO attempt_service_provisioning(attempt_id,report,evidence,recorded_at_ms) VALUES($1,'started',$2,$3)")
        .bind(attempt)
        .bind(&evidence)
        .bind((state.clock)().timestamp_millis())
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    // No slot report at all: a refused launch ran nothing, so it settles at once.
    assert_eq!(
        stopped_settlement::settle(&state, attempt).await.unwrap(),
        Settlement::Settled
    );
    let view = show(&c, attempt).await;
    assert_eq!(view["effects"]["kind"], "quiescent", "{view}");
    assert_eq!(
        view["effects"]["receipt"]["id"],
        json!(format!(
            "{}{attempt}",
            stopped_settlement::EFFECTS_LAUNCH_REFUSED
        )),
        "{view}"
    );
    assert_eq!(blockers(&view), Vec::<String>::new(), "{view}");
    let settled = &view["stopped_settlement"];
    assert_eq!(settled["trigger"], "launch_refused", "{view}");
    assert_eq!(settled["effects_disposition"], "launch_refused", "{view}");
    assert_eq!(settled["source_disposition"], "input_export", "{view}");
    assert_eq!(
        settled["evidence"]["source"]["reason"],
        "launch_refused_before_harness"
    );
    assert_eq!(
        settled["evidence"]["effects"]["service_provisioning"]["services"][0]["reason"],
        "required_service_unavailable"
    );
    retried(&c, attempt).await;
}

/// Task 0643291e: an attempt stopped with a native stop receipt and handed
/// off. Its worker reported the slot held and then went quiet, so no fresh
/// slot report ever freed it, and its report was not yet overdue. Once the
/// execution deadline passed, nothing about it could change any more, yet
/// effects stayed `unknown` and retention `pending` with no settlement row.
/// The expired deadline now makes it due: one sweep page settles it.
#[tokio::test]
async fn an_expired_execution_deadline_settles_a_handed_off_stopped_attempt() {
    let mut c = setup().await;
    let start = stopped(&mut c).await;
    let attempt = start.binding.attempt_id;
    let pool = c.env.env.pool.clone();
    sqlx::query(
        "INSERT INTO attempt_handoffs(attempt_id,node_id,reason,requested_at) VALUES($1,$2,'owner_stop',now())",
    )
    .bind(attempt)
    .bind(c.env.env.node)
    .execute(&pool)
    .await
    .unwrap();
    let (deadline, stopped_at): (i64, i64) = sqlx::query_as(
        "SELECT (h.state->>'execution_deadline_ms')::bigint,
                (convert_from(s.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint
         FROM profiled_authority_hot h JOIN profiled_stopped_receipts s USING(attempt_id)
         WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&pool)
    .await
    .unwrap();
    let (deadline, stopped_at) = (deadline as u64, stopped_at as u64);
    let overdue_at = stopped_at + aq_server::stall::settings::DEFAULT_REPORT_OVERDUE_SECS * 1000;
    assert!(deadline < overdue_at, "{deadline} {overdue_at}");
    // The worker's last report still lists the slot; then it goes quiet.
    report_slots(&c, stopped_at, [1]).await;
    let at = |ms: u64| {
        let mut state = c.env.env.state.clone();
        state.clock = std::sync::Arc::new(move || {
            chrono::DateTime::from_timestamp_millis(ms as i64).unwrap()
        });
        state
    };
    // Before the deadline reconcile effects, but protect source still held locally.
    assert_eq!(
        stopped_settlement::settle(&at(deadline - 1), attempt)
            .await
            .unwrap(),
        Settlement::Partial
    );
    assert_eq!(
        show(&c, attempt).await["stopped_settlement"]["trigger"],
        "stop_recorded"
    );

    let state = at(deadline);
    let progress = stopped_settlement::Sweep::default()
        .tick(&state)
        .await
        .unwrap();
    assert_eq!(
        (progress.inspected, progress.closed, progress.refused),
        (1, 1, 0),
        "{progress:?}"
    );
    let view = show(&c, attempt).await;
    assert_eq!(view["effects"]["kind"], "quiescent", "{view}");
    assert_eq!(view["retention"]["kind"], "retained", "{view}");
    assert_eq!(blockers(&view), Vec::<String>::new(), "{view}");
    let settled = &view["stopped_settlement"];
    assert_eq!(settled["trigger"], "execution_deadline_expired", "{view}");
    assert_eq!(settled["effects_disposition"], "reconciled", "{view}");
    assert_eq!(settled["source_disposition"], "input_export", "{view}");
    // It stopped before its deadline: no typed `deadline_expired` result.
    assert!(settled["evidence"]["deadline_expired"].is_null(), "{view}");
    assert_eq!(
        stopped_settlement::settle(&state, attempt).await.unwrap(),
        Settlement::Unchanged
    );
}

/// A slot reported with a hold code settles its stopped attempt in that pass, without waiting
/// for the report to be overdue. The codes of a worker still at work, and a report from before
/// the stop, do not.
#[tokio::test]
async fn a_slot_hold_code_settles_the_stopped_attempt_at_once() {
    let mut c = setup().await;
    let start = stopped(&mut c).await;
    let attempt = start.binding.attempt_id;
    let now = (c.env.env.state.clock)().timestamp_millis() as u64;
    let trigger = async || show(&c, attempt).await["stopped_settlement"]["trigger"].clone();
    let state = at(&c, now + 10);
    report_code(&c, now - 60_000, "result_source_retention_failed").await;
    stopped_settlement::settle(&state, attempt).await.unwrap();
    assert_eq!(trigger().await, "stop_recorded", "reported before the stop");
    for (n, code) in ["finishing_attempt", "recovery_retry"].iter().enumerate() {
        report_code(&c, now + 1 + n as u64, code).await;
        stopped_settlement::settle(&state, attempt).await.unwrap();
        assert_eq!(trigger().await, "stop_recorded", "{code}");
    }

    report_code(&c, now + 5, "result_source_retention_failed").await;
    stopped_settlement::settle(&state, attempt).await.unwrap();
    let view = show(&c, attempt).await;
    let settled = &view["stopped_settlement"];
    assert_eq!(settled["trigger"], "slot_held", "{view}");
    assert_eq!(settled["evidence"]["trigger_at_ms"], now + 5, "{view}");
    assert_eq!(
        settled["evidence"]["slot"]["hold_code"], "result_source_retention_failed",
        "{view}"
    );
    assert_eq!(view["retention"]["kind"], "retained", "{view}");
    assert_eq!(blockers(&view), Vec::<String>::new(), "{view}");
}

/// The time a stopped attempt's worker has to report is a Setting, and 0 switches it off.
#[tokio::test]
async fn the_report_limit_of_a_stopped_attempt_is_a_setting_and_zero_is_never() {
    let mut c = setup().await;
    let start = stopped(&mut c).await;
    let attempt = start.binding.attempt_id;
    let now = (c.env.env.state.clock)().timestamp_millis() as u64;
    let trigger = async || show(&c, attempt).await["stopped_settlement"]["trigger"].clone();
    let state = at(&c, now + 6_000);
    for (seconds, expected) in [
        (0, "stop_recorded"),
        (3600, "stop_recorded"),
        (5, "report_overdue"),
    ] {
        report_overdue_secs(&c, seconds).await;
        stopped_settlement::settle(&state, attempt).await.unwrap();
        assert_eq!(trigger().await, expected, "{seconds}");
    }
}

/// A terminal custody acknowledgement is independent of the agent channel and
/// of hot retention. Once the unchanged worker has finished retaining its source,
/// it can confirm the existing input export while its slot is still finishing.
/// That acknowledgement alone must not steal a still-pending result report.
#[tokio::test]
async fn terminal_custody_confirmation_does_not_steal_a_finishing_workers_report() {
    use aq_profiled_state::terminal_retention::{Owner, Reply, Request, RetentionIdentity};
    let mut c = setup().await;
    let start = stopped(&mut c).await;
    let attempt = start.binding.attempt_id;
    let state = &c.env.env.state;
    let now = (state.clock)().timestamp_millis() as u64;
    report_slots(&c, now - 1, [1]).await;
    assert_eq!(
        stopped_settlement::settle(state, attempt).await.unwrap(),
        Settlement::Partial
    );
    assert_eq!(show(&c, attempt).await["retention"]["kind"], "pending");
    let mut tx = c.env.env.pool.begin().await.unwrap();
    let linked =
        aq_server::profiled_execution::source_exports::load_linked_locked(&mut tx, attempt)
            .await
            .unwrap();
    let manifest = linked.manifest().clone();
    tx.commit().await.unwrap();
    let hot = super::authority_state(&c, attempt).await;
    let request = Request {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        binding: start.binding.clone(),
        owner: Owner {
            reservation_id: start.reservation_id,
            guardian_id: start.guardian_id,
            launch_id: start.launch_id,
        },
        grant_id: start.grant_id,
        stopped_receipt: serde_json::from_value(hot["stop"]["receipt"].clone()).unwrap(),
        retention: RetentionIdentity::SourceExport {
            artifact_id: manifest.artifact_id,
            manifest_digest: serde_json::from_value(json!(manifest.manifest_digest)).unwrap(),
            checkpoint: manifest.checkpoint.hex,
        },
    };
    let reply = aq_server::profiled_execution::terminal_retention::confirm(
        state,
        &auth(&c).await,
        &request,
    )
    .await
    .unwrap();
    assert!(matches!(reply, Reply::Confirmed { .. }), "{reply:?}");
    // Confirmation itself grants nothing and never changes the hot projection.
    assert_eq!(show(&c, attempt).await["retention"]["kind"], "pending");
    assert_eq!(
        stopped_settlement::settle(state, attempt).await.unwrap(),
        Settlement::Unchanged
    );
    let finishing = show(&c, attempt).await;
    assert_eq!(finishing["retention"]["kind"], "pending");
    assert_eq!(
        finishing["stopped_settlement"]["source_disposition"],
        "worker_report_pending"
    );
    assert_eq!(
        finishing["stopped_settlement"]["evidence"]["source"]["blocker"],
        "stopped_report_recovery_required"
    );
    assert!(blockers(&finishing).contains(&"source_not_retained".to_owned()));
    // The worker finishes. Only now may the source owner close the gap.
    report_slots(&c, now, []).await;
    let progress = stopped_settlement::Sweep::default()
        .tick(state)
        .await
        .unwrap();
    assert_eq!(
        (progress.inspected, progress.closed, progress.refused),
        (1, 1, 0)
    );
    let view = show(&c, attempt).await;
    assert_eq!(view["effects"]["kind"], "quiescent", "{view}");
    assert_eq!(view["retention"]["kind"], "retained", "{view}");
    assert_eq!(view["stopped_settlement"]["trigger"], "slot_freed");
    assert_eq!(
        view["stopped_settlement"]["evidence"]["terminal_retention_confirmed"],
        true
    );
    assert_eq!(blockers(&view), Vec::<String>::new());
}

/// The worker process restarted: the node now runs a new boot, and its fresh
/// slot report of that boot still lists the stopped attempt's slot as
/// unavailable. The process that ran the attempt is gone, so the slot counts
/// as freed (`worker_boot_changed`) whatever the new report says about it.
#[tokio::test]
async fn a_restarted_worker_frees_the_slot_and_settles_the_stopped_attempt() {
    let mut c = setup().await;
    let start = stopped(&mut c).await;
    let attempt = start.binding.attempt_id;
    let state = c.env.env.state.clone();
    let old_boot = c.request.identity.boot_id;
    let new_boot = Uuid::new_v4();
    assert_ne!(old_boot, new_boot);
    let now = (state.clock)().timestamp_millis() as u64;
    // Still the attempt's own boot, slot held: its result may yet come.
    report_slots(&c, now - 2, [1]).await;
    assert_eq!(
        stopped_settlement::settle(&state, attempt).await.unwrap(),
        Settlement::Partial
    );

    // The worker restarts under a new boot and reports slot 1 unavailable.
    restart(&c, new_boot).await;
    report_slots_from(&c, new_boot, now, now, [1]).await;
    let progress = stopped_settlement::Sweep::default()
        .tick(&state)
        .await
        .unwrap();
    assert_eq!(
        (progress.inspected, progress.closed, progress.refused),
        (1, 1, 0),
        "{progress:?}"
    );
    let view = show(&c, attempt).await;
    assert_eq!(view["effects"]["kind"], "quiescent", "{view}");
    assert_eq!(view["retention"]["kind"], "retained", "{view}");
    assert_eq!(blockers(&view), Vec::<String>::new(), "{view}");
    let settled = &view["stopped_settlement"];
    assert_eq!(settled["trigger"], "slot_freed", "{view}");
    assert_eq!(settled["effects_disposition"], "reconciled", "{view}");
    assert_eq!(
        settled["evidence"]["slot"]["reason"], "worker_boot_changed",
        "{view}"
    );
    assert_eq!(
        settled["evidence"]["slot"]["report_state"], "fresh",
        "{view}"
    );
    assert_eq!(
        stopped_settlement::settle(&state, attempt).await.unwrap(),
        Settlement::Unchanged
    );
    retried(&c, attempt).await;
}

/// Negative control: the same restart seen only through a stale slot report
/// frees nothing (`fresh_slot_report_missing`); the fresh report then does.
#[tokio::test]
async fn a_stale_slot_report_from_a_new_boot_does_not_free_the_slot() {
    let mut c = setup().await;
    let start = stopped(&mut c).await;
    let attempt = start.binding.attempt_id;
    let state = c.env.env.state.clone();
    let new_boot = Uuid::new_v4();
    let now = (state.clock)().timestamp_millis() as u64;
    restart(&c, new_boot).await;
    let received = now - aq_machine_control::slot_availability::FRESH_MS;
    report_slots_from(&c, new_boot, received, received, [1]).await;
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let seen = aq_machine_control::slot_availability::latest(&mut conn, c.env.env.node, now)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        seen.state,
        aq_machine_control::slot_availability::SlotAvailabilityState::Stale
    );
    assert_eq!(
        stopped_settlement::settle(&state, attempt).await.unwrap(),
        Settlement::Partial
    );
    let progress = stopped_settlement::Sweep::default()
        .tick(&state)
        .await
        .unwrap();
    assert_eq!(progress.closed, 0, "{progress:?}");
    let view = show(&c, attempt).await;
    assert_eq!(
        view["stopped_settlement"]["trigger"], "stop_recorded",
        "{view}"
    );
    assert_eq!(view["effects"]["kind"], "quiescent", "{view}");
    assert_eq!(view["retention"]["kind"], "pending", "{view}");

    // A fresh report of the new boot makes the same state settle.
    report_slots_from(&c, new_boot, now, now, [1]).await;
    assert_eq!(
        stopped_settlement::settle(&state, attempt).await.unwrap(),
        Settlement::Settled
    );
    assert_eq!(
        show(&c, attempt).await["stopped_settlement"]["evidence"]["slot"]["reason"],
        "worker_boot_changed"
    );
}

/// `state` with its clock fixed at `ms`.
fn at_ms(c: &Case, ms: u64) -> aq_server::AppState {
    let mut state = c.env.env.state.clone();
    state.clock =
        std::sync::Arc::new(move || chrono::DateTime::from_timestamp_millis(ms as i64).unwrap());
    state
}

/// The settlement row's own times and the server time of the evidence its
/// trigger cites.
fn row_times(view: &Value) -> (u64, u64, u64) {
    let settled = &view["stopped_settlement"];
    (
        settled["recorded_at_ms"].as_u64().unwrap(),
        settled["updated_at_ms"].as_u64().unwrap(),
        settled["evidence"]["trigger_at_ms"].as_u64().unwrap(),
    )
}

/// Task d1f7587e, first ordering: the worker reports Stopped through the
/// route, and only after the acknowledgement does it free the slot. Effects
/// known at the stop are recorded before the route answers, so they precede
/// the slot release; the slot release later only adds its trigger and source.
#[tokio::test]
async fn effects_known_at_the_stop_are_recorded_before_the_slot_is_released() {
    let mut c = setup().await;
    super::super::holds::owner_actions(&mut c).await;
    set_max_agents(&c, 2).await;
    register(&c, 2, None).await;
    let offer = offered(&c, 1).await;
    let start = super::super::lost::running_started(&mut c, &offer).await;
    let attempt = start.binding.attempt_id;
    aq_server::profiled_execution::stopped::report_stop(
        &c.env.env.state,
        &auth(&c).await,
        &common::native_started::stop_request(&start),
    )
    .await
    .unwrap();
    // Acknowledged: effects are already terminal, while the slot is still held.
    let acked = show(&c, attempt).await;
    assert_eq!(acked["effects"]["kind"], "quiescent", "{acked}");
    assert_eq!(acked["retention"]["kind"], "pending", "{acked}");
    let receipt = acked["effects"]["receipt"].clone();
    let settled = &acked["stopped_settlement"];
    assert_eq!(settled["trigger"], "stop_recorded", "{acked}");
    assert_eq!(settled["effects_disposition"], "reconciled", "{acked}");
    let (recorded, _, cited) = row_times(&acked);
    assert_eq!(
        json!(cited),
        settled["evidence"]["stopped_at_ms"],
        "{acked}"
    );
    assert!(recorded >= cited, "{acked}");

    // The worker frees the slot after the acknowledgement; the sweep settles source.
    let freed = recorded + 26_000;
    report_slots(&c, freed, []).await;
    let state = at_ms(&c, freed + 4_000);
    let progress = stopped_settlement::Sweep::default()
        .tick(&state)
        .await
        .unwrap();
    assert_eq!(
        (progress.inspected, progress.closed),
        (1, 1),
        "{progress:?}"
    );
    let view = show(&c, attempt).await;
    assert_eq!(
        view["effects"]["receipt"], receipt,
        "effects predate the release"
    );
    assert_eq!(view["retention"]["kind"], "retained", "{view}");
    assert_eq!(
        view["stopped_settlement"]["trigger"], "slot_freed",
        "{view}"
    );
    let (recorded, updated, cited) = row_times(&view);
    assert_eq!(cited, freed, "{view}");
    assert_eq!(
        view["stopped_settlement"]["evidence"]["slot"]["report_received_at_ms"],
        json!(freed)
    );
    assert!(recorded >= cited && updated >= recorded, "{view}");
}

/// Task d1f7587e, second ordering (attempt f3a5f4d9): a pass while the slot
/// was still held created the row as `stop_recorded`; the slot release was
/// received 26 s later. The `slot_freed` row must not keep the earlier record
/// time: `recorded_at_ms` is when its current trigger was recorded, never
/// before the slot report it cites, and a later unchanged pass keeps the
/// cited report.
#[tokio::test]
async fn a_slot_freed_settlement_is_never_recorded_before_the_report_it_cites() {
    let mut c = setup().await;
    let start = stopped(&mut c).await;
    let attempt = start.binding.attempt_id;
    let t = (c.env.env.state.clock)().timestamp_millis() as u64;
    report_slots(&c, t, [1]).await;
    assert_eq!(
        stopped_settlement::settle(&at_ms(&c, t + 1_000), attempt)
            .await
            .unwrap(),
        Settlement::Partial
    );
    let early = show(&c, attempt).await;
    assert_eq!(early["stopped_settlement"]["trigger"], "stop_recorded");
    assert_eq!(early["effects"]["kind"], "quiescent", "{early}");
    assert_eq!(row_times(&early).0, t + 1_000);

    let freed = t + 26_000;
    report_slots(&c, freed, []).await;
    assert_eq!(
        stopped_settlement::settle(&at_ms(&c, t + 30_000), attempt)
            .await
            .unwrap(),
        Settlement::Settled
    );
    let view = show(&c, attempt).await;
    let settled = &view["stopped_settlement"];
    assert_eq!(settled["trigger"], "slot_freed", "{view}");
    assert_eq!(settled["evidence"]["slot"]["reason"], "slot_reported_free");
    let (recorded, updated, cited) = row_times(&view);
    assert_eq!(cited, freed, "{view}");
    assert_eq!((recorded, updated), (t + 30_000, t + 30_000), "{view}");

    // A newer report changes nothing: the row keeps its trigger evidence.
    report_slots(&c, t + 40_000, []).await;
    assert_eq!(
        stopped_settlement::settle(&at_ms(&c, t + 41_000), attempt)
            .await
            .unwrap(),
        Settlement::Unchanged
    );
    let again = show(&c, attempt).await;
    assert_eq!(row_times(&again), (recorded, updated, cited), "{again}");
}
