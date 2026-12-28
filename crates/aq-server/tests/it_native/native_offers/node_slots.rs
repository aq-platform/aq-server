//! Multi-slot admission uses the production HTTP, SQL, grant and lost-release owners.
//! Graph, Git and host observations are synthetic; no physical worker is qualified.
use super::*;
use aq_admission::{startup::NativeOffer, transport::Register};
use aq_manual_sessions::held_slot_diagnostics;
use aq_server::profiled_execution::{lost, registration};
use common::native_offer::Case;
use serde_json::json;

#[path = "node_slots/available_diagnosis.rs"]
mod available_diagnosis;
#[path = "node_slots/deadline_report.rs"]
mod deadline_report;
#[path = "node_slots/reboot_stop.rs"]
mod reboot_stop;
#[path = "node_slots/recovery_drill.rs"]
mod recovery_drill;
#[path = "node_slots/stopped_settlement.rs"]
mod stopped_settlement;

async fn auth(c: &Case) -> aq_server::worker_api::AuthenticatedNode {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "authorization",
        format!("Bearer {}", c.env.env.credential).parse().unwrap(),
    );
    aq_server::worker_api::authenticate_context(&c.env.env.state, &headers)
        .await
        .unwrap()
}
pub(super) async fn register(c: &Case, slots: u32, boot: Option<Uuid>) -> Register {
    let raw: Value = sqlx::query_scalar(
        "SELECT state#>'{native,request}' FROM execution_nodes WHERE node_id=$1",
    )
    .bind(c.env.env.node)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    let mut request: Register = serde_json::from_value(raw).unwrap();
    request.operation_id = Uuid::new_v4();
    if let Some(boot) = boot {
        request.identity.boot_id = boot;
    }
    registration::register_slots(&c.env.env.state, &auth(c).await, &request, Some(slots))
        .await
        .unwrap();
    request
}
async fn set_max_agents(c: &Case, count: i32) {
    sqlx::query("UPDATE worker_settings SET max_agents=$2 WHERE kind='node' AND id=$1")
        .bind(c.env.env.node.to_string())
        .bind(count)
        .execute(&c.env.env.pool)
        .await
        .unwrap();
}

/// The stored compute release (0185) equals the compute proof for every
/// attempt of the database, whatever lifecycle step just committed.
async fn assert_stored_release(c: &Case) {
    let drift: Vec<(Uuid, Option<bool>, bool)> = sqlx::query_as(
        "SELECT a.attempt_id,c.released,NOT native_attempt_holds_compute(a.attempt_id,a.node_id) \
         FROM execution_attempts a LEFT JOIN execution_attempt_compute c USING(attempt_id) \
         WHERE c.released IS DISTINCT FROM NOT native_attempt_holds_compute(a.attempt_id,a.node_id)",
    )
    .fetch_all(&c.env.env.pool)
    .await
    .unwrap();
    assert!(
        drift.is_empty(),
        "stored release differs from the proof: {drift:?}"
    );
}

async fn authority_state(c: &Case, attempt: Uuid) -> Value {
    sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
        .bind(attempt)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}

async fn assert_recorded_slot(c: &Case, offer: &NativeOffer, slot: i32) {
    let binding = &offer.offered.offer.binding;
    let stored: (Uuid, Uuid, i32) = sqlx::query_as(
        "SELECT a.offer_id,s.node_id,s.slot FROM execution_attempts a
         JOIN execution_attempt_slots s USING(attempt_id) WHERE a.attempt_id=$1",
    )
    .bind(binding.attempt_id)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(stored, (binding.offer_id, c.env.env.node, slot));
}

pub(super) async fn poll_slot(c: &Case, slot: u32) -> Vec<NativeOffer> {
    poll_status(c, slot).await.1
}
/// Polls until `slot` is offered work, as a worker does. A poll waits only 750 ms
/// for offer assembly (`producer::workflow::poll`); slower assembly (a loaded CI
/// runner) continues in the background, further polls of the slot return an empty
/// page until it finishes, and a later poll redelivers the published offer. A
/// fixed number of back-to-back polls therefore cannot wait for it.
pub(super) async fn offered(c: &Case, slot: u32) -> NativeOffer {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let mut offers = poll_slot(c, slot).await;
        if !offers.is_empty() {
            return offers.remove(0);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "slot {slot} received no offer in 30 s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn both_ready_tasks_start_after_waiting_for_one_export_slot_on_the_same_base() {
    let mut c = setup().await;
    set_max_agents(&c, 2).await;
    register(&c, 2, None).await;
    c.mode.store(7, Ordering::SeqCst);
    let source = c.env.env.state.source_retention.clone().unwrap();
    let busy = source.bulk().try_acquire().unwrap();
    let (first, second) = tokio::join!(poll_slot(&c, 1), poll_slot(&c, 2));
    assert!(first.is_empty() && second.is_empty());
    // An empty poll may return while selection still runs. Keep the export
    // permit occupied and observe each claim reaching the reservation wait.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    for task in [c.env.lineage.task_id, c.second_task] {
        loop {
            let readiness = super::holds::work(&c, task).await;
            if let Some(refusal) = readiness["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .find(|reason| reason["source_code"] == "source_export_capacity_busy")
            {
                let claim = &readiness["offer_assembly"]["claim_id"];
                assert!(claim.is_string());
                assert_eq!(&refusal["claim_id"], claim);
                assert_eq!(refusal["stage"], "source export reservation");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{task}: {readiness}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
    drop(busy);
    let (first, second) = tokio::join!(offered(&c, 1), offered(&c, 2));
    let first_task = first.offered.offer.manifest.bindings.task_id;
    let second_task = second.offered.offer.manifest.bindings.task_id;
    assert_ne!(first_task, second_task);
    assert!([first_task, second_task].contains(&c.second_task));
    let a = super::lost::running_started(&mut c, &first).await;
    let b = super::lost::running_started(&mut c, &second).await;
    for start in [a, b] {
        assert_eq!(
            authority_state(&c, start.binding.attempt_id).await["stop"]["kind"],
            "running"
        );
    }
}

#[tokio::test]
async fn abandoning_without_a_source_receipt_allows_a_fresh_retry_and_grant() {
    abandon_then_retry(false).await;
}

#[tokio::test]
async fn abandon_then_replacement_waits_for_an_unsatisfied_cross_project_prerequisite() {
    abandon_then_retry(true).await;
}

async fn abandon_then_retry(cross_project: bool) {
    let mut c = setup().await;
    super::holds::owner_actions(&mut c).await;
    set_max_agents(&c, 2).await;
    register(&c, 2, None).await;
    let first = offered(&c, 1).await;
    let task = first.offered.offer.manifest.bindings.task_id;
    let pool = c.env.env.pool.clone();
    let pickup = || async {
        sqlx::query_as::<_, (Uuid, bool, bool, Option<i64>)>(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/stall/followthrough/pickup.sql"
        )))
        .bind(vec![task])
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(pickup().await, (task, true, true, None));
    let start = super::lost::running_started(&mut c, &first).await;
    let (_, held, awaiting_start, started) = pickup().await;
    assert!(held && !awaiting_start && started.is_some());
    let previous = start.binding.attempt_id;
    aq_server::profiled_execution::stopped::record(
        &c.env.env.state,
        &auth(&c).await,
        &common::native_started::stop_request(&start),
    )
    .await
    .unwrap();
    assert_eq!(pickup().await, (task, true, false, None));
    assert!(authority_state(&c, previous).await["retention"]["receipt"].is_null());

    let source_of = |attempt| {
        sqlx::query_as::<_, (Uuid, Value, String)>(
            "SELECT x.operation_id, l.execution_spec->'task',
                    convert_from(e.request_bytes,'UTF8')::jsonb #>> '{base,hex}'
             FROM profiled_launch_source_exports x
             JOIN profiled_launches l USING (attempt_id)
             JOIN profiled_source_exports e USING (operation_id)
             WHERE x.attempt_id=$1",
        )
        .bind(attempt)
        .fetch_one(&c.env.env.pool)
    };
    let (old_export, old_revision, base) = source_of(previous).await.unwrap();
    *c.refused_retention.lock().unwrap() = Some((old_export, 0));
    if cross_project {
        c.remote_blockers
            .lock()
            .unwrap()
            .push((Uuid::new_v4(), "active"));
    }
    let abandonment = aq_server::build_admin_router(c.env.env.state.clone())
        .oneshot(
            axum::http::Request::post(format!("/api/execution/attempts/{previous}/disposition"))
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({
                        "operation_id": Uuid::new_v4(), "reason": "slot_reassigned"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(abandonment.status(), 200);
    let (status, retry) = super::holds::retry_with(&c, Uuid::new_v4(), None, true).await;
    assert_eq!(status, 200, "{retry}");
    assert_eq!(retry["data"]["disposition"], "confirmed", "{retry}");

    if cross_project {
        // Local Context and ready-list responses contain no remote edge.
        // Even after abandonment and retry, the aggregate must prevent pickup.
        super::holds::nothing_offered(&c).await;
        assert_eq!(super::holds::attempts(&c).await, 1);
        let readiness = super::holds::work(&c, task).await;
        assert_eq!(readiness["state"], "waiting", "{readiness}");
        assert_eq!(
            readiness["blocker_counts"],
            json!({"total":"1","satisfied":"0","unsatisfied":"1"})
        );
        assert_eq!(readiness["blockers"][0]["satisfied"], false);
        c.remote_blockers.lock().unwrap()[0].1 = "completed";
    }
    let next = offered(&c, 2).await;
    let id = next.offered.offer.binding.attempt_id;
    assert_eq!(
        next.offered.offer.manifest.bindings.task_id,
        c.env.lineage.task_id
    );
    let (new_export, new_revision, new_base) = source_of(id).await.unwrap();
    assert_eq!(new_revision, old_revision);
    assert_eq!(new_base, base);
    assert_ne!(new_export, old_export);
    assert_eq!(pickup().await, (task, true, true, None));
    let next = super::lost::running_started(&mut c, &next).await;
    assert_eq!(next.binding.attempt_id, id);
    assert_eq!(*c.refused_retention.lock().unwrap(), Some((old_export, 0)));
}

#[tokio::test]
async fn publication_retries_the_same_assembly_after_a_slot_lock_timeout() {
    use std::time::Duration;

    let c = setup().await;
    let pool = &c.env.env.pool;
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM node_allocation WHERE node_id=$1 FOR UPDATE")
        .bind(c.env.env.node)
        .execute(&mut *lock)
        .await
        .unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await
        .unwrap();
    let release = async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE NOT granted AND $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(pool)
            .await
            .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        // Publication's first transaction has a 2s lock timeout.
        tokio::time::sleep(Duration::from_millis(2_050)).await;
        lock.commit().await.unwrap();
    };
    let (first, ()) = tokio::join!(poll_slot(&c, 1), release);
    assert!(first.is_empty());
    common::native_offer::assembled(&c).await;
    let claimed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM execution_attempts WHERE node_id=$1 AND holds_task",
    )
    .bind(c.env.env.node)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        claimed, 1,
        "the first poll publishes without starting another assembly"
    );
}

#[tokio::test]
async fn a_refused_publication_releases_staging_and_retains_the_artifacts() {
    let c = setup().await;
    let pool = &c.env.env.pool;
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM node_allocation WHERE node_id=$1 FOR UPDATE")
        .bind(c.env.env.node)
        .execute(&mut *lock)
        .await
        .unwrap();
    assert!(poll_slot(&c, 1).await.is_empty());
    // Keep the publication lock through every bounded retry of this assembly.
    common::native_offer::assembled(&c).await;
    let (stages, closed, pins, objects, attempts): (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM admission_offer_stages),
                (SELECT count(*) FROM admission_offer_stages WHERE closed_at_ms IS NOT NULL),
                (SELECT count(*) FROM admission_offer_stage_pins),
                (SELECT count(*) FROM admission_artifacts WHERE offer_staged),
                (SELECT count(*) FROM execution_attempts WHERE node_id=$1 AND holds_task)",
    )
    .bind(c.env.env.node)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((stages, closed, pins, attempts), (1, 1, 0, 0));
    assert!(objects > 0, "finished assemblies retain their exact bytes");
    let (charged, legacy): (i64, i64) = sqlx::query_as(
        "SELECT usage.scope_rows,
            (SELECT count(*) FROM admission_artifacts a WHERE a.owner_key=s.project_id::text
             AND NOT a.offer_staged AND a.created_at_ms>=$1-600000
             AND NOT EXISTS(SELECT 1 FROM profiled_launch_artifacts l WHERE l.artifact_id=a.artifact_id))
         FROM admission_offer_stages s CROSS JOIN LATERAL sealed_history_usage('admission_artifacts',s.project_id,$1) usage",
    )
    .bind((c.env.env.state.clock)().timestamp_millis())
    .fetch_one(pool).await.unwrap();
    assert_eq!(
        charged, legacy,
        "the charged rows no longer include the refused assembly"
    );
    lock.commit().await.unwrap();
    let next = offered(&c, 1).await;
    let claim: bool =
        sqlx::query_scalar("SELECT holds_task FROM execution_attempts WHERE attempt_id=$1")
            .bind(next.offered.offer.binding.attempt_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(
        claim,
        "the normal next poll can admit one replacement offer"
    );
}

#[tokio::test]
async fn running_siblings_redeliver_to_their_slot_restart_and_release_independently() {
    let mut c = setup().await;
    let node = c.env.env.node;
    register(&c, 2, None).await;
    c.mode.store(7, Ordering::SeqCst);
    let first = offered(&c, 1).await;
    assert_eq!(
        offered(&c, 1).await.offered.offer.binding,
        first.offered.offer.binding
    );
    assert_stored_release(&c).await;
    let a = super::lost::running(&mut c, &first).await;
    assert_stored_release(&c).await;
    // Reopen the production store while A runs: reservations and boot are durable.
    c.env.env.state.store =
        aq_server::store::Store::connect_with((*c.env.env.pool.connect_options()).clone())
            .await
            .unwrap();
    let second = offered(&c, 2).await;
    assert_ne!(
        first.offered.offer.binding.attempt_id,
        second.offered.offer.binding.attempt_id
    );
    assert!(poll_slot(&c, 1).await.is_empty());
    assert_eq!(
        offered(&c, 2).await.offered.offer.binding,
        second.offered.offer.binding
    );
    assert!(poll_slot(&c, 3).await.is_empty());
    let b = super::lost::running(&mut c, &second).await;
    assert_stored_release(&c).await;
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let slots = aq_machine_control::slots::view(&mut conn, node)
        .await
        .unwrap();
    assert_eq!((slots.total, slots.occupied, slots.idle), (2, 2, 0));
    drop(conn);
    set_max_agents(&c, 1).await;
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let lowered = aq_machine_control::slots::view(&mut conn, node)
        .await
        .unwrap();
    assert_eq!((lowered.total, lowered.occupied, lowered.idle), (1, 2, 0));
    drop(conn);
    assert!(poll_slot(&c, 3).await.is_empty());
    set_max_agents(&c, 2).await;
    // A same-boot count refresh is accepted under load; Settings still caps at two.
    register(&c, 3, None).await;
    assert!(poll_slot(&c, 3).await.is_empty());
    let old = c.request.identity.boot_id;
    let new = Uuid::new_v4();
    register(&c, 2, Some(new)).await;
    assert_stored_release(&c).await;
    let mut tx = c.env.env.pool.begin().await.unwrap();
    assert!(
        registration::current_runtime_locked(&c.env.env.state, &mut tx, node, old)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
    let before = authority_state(&c, b).await;
    let auth = auth(&c).await;
    let req = super::lost::crash_request(a);
    lost::release(&c.env.env.state, &auth, &req).await.unwrap();
    assert_stored_release(&c).await;
    lost::release(&c.env.env.state, &auth, &req).await.unwrap();
    let after = authority_state(&c, b).await;
    assert_eq!(before, after, "late/duplicate A evidence must not change B");
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let slots = aq_machine_control::slots::view(&mut conn, node)
        .await
        .unwrap();
    assert!(slots.free(1));
    assert!(!slots.free(2));
    sqlx::query("UPDATE worker_settings SET max_agents=1 WHERE kind='node' AND id=$1")
        .bind(node.to_string())
        .execute(&mut *conn)
        .await
        .unwrap();
    let slots = aq_machine_control::slots::view(&mut conn, node)
        .await
        .unwrap();
    assert_eq!((slots.total, slots.occupied, slots.idle), (1, 1, 0));
    assert!(!slots.free(1));
    drop(conn);
    lost::release(&c.env.env.state, &auth, &super::lost::crash_request(b))
        .await
        .unwrap();
    let held:i64=sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE node_id=$1 AND native_attempt_holds_compute(attempt_id,node_id)").bind(node).fetch_one(&c.env.env.pool).await.unwrap();
    assert_eq!(held, 0);
    assert_stored_release(&c).await;
}

#[tokio::test]
async fn an_old_worker_is_one_slot_even_when_the_setting_is_two() {
    let (c, first) = common::native_offer::published().await;
    c.mode.store(7, Ordering::SeqCst);
    assert!(poll_slot(&c, 2).await.is_empty());
    assert_recorded_slot(&c, &first, 1).await;
    assert_eq!(
        offered(&c, 1).await.offered.offer.binding,
        first.offered.offer.binding
    );
    let attempts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE node_id=$1")
            .bind(c.env.env.node)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(attempts, 1);
}

#[tokio::test]
async fn free_slot_report_flags_cancelling_attempt_without_releasing_it() {
    let mut c = setup().await;
    let node = c.env.env.node;
    let boot = c.request.identity.boot_id;
    set_max_agents(&c, 8).await;
    register(&c, 8, None).await;
    c.mode.store(7, Ordering::SeqCst);

    let offer = offered(&c, 8).await;
    let start = super::lost::running_started(&mut c, &offer).await;
    let binding = &start.binding;
    let attempt = binding.attempt_id;
    aq_server::profiled_execution::cancellation::cancel(
        &c.env.env.state,
        attempt,
        Uuid::new_v4(),
        "Cancel the running fixture",
    )
    .await
    .unwrap();
    let before = authority_state(&c, attempt).await;
    let app = aq_server::build_admin_router(c.env.env.state.clone());
    let path = format!("/api/execution/attempts/{attempt}");
    let read_attempt = async || {
        let (status, view) = common::selection::call(&app, &path, None, "owner@localhost").await;
        assert_eq!(status, axum::http::StatusCode::OK, "{view}");
        view
    };
    let read_candidate = async || read_attempt().await.get("slot_recovery_candidate").cloned();
    assert!(read_candidate().await.is_none());

    let worker = aq_server::build_worker_router(c.env.env.state.clone());
    let post_report = async |report: aq_swarm::machine::MachineReport| {
        let response = worker
            .clone()
            .oneshot(
                axum::http::Request::post("/v1/worker/machine")
                    .header("authorization", format!("Bearer {}", c.env.env.credential))
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&report).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(status, axum::http::StatusCode::OK, "{bytes:?}");
    };
    let now = (c.env.env.state.clock)().timestamp_millis() as u64;
    post_report(machine_report(node, boot, now - 2, [1, 5, 8])).await;
    assert!(read_candidate().await.is_none());
    post_report(machine_report(node, boot, now - 1, [1, 5])).await;
    let view = read_attempt().await;
    let mut candidate = json!({
        "reason": "slot_not_reported_held",
        "node_id": node,
        "offer_id": binding.offer_id,
        "slot": 8,
        "assignment_boot_id": boot,
        "assignment_generation": binding.assignment_generation,
        "report_boot_id": boot,
        "report_age_ms": 0,
    });
    assert_eq!(view["slot_recovery_candidate"], candidate);
    assert_eq!(view["status"], "cancelling");
    assert_eq!(view["holds_task"], true);
    for blocker in ["stop_not_proven", "effects_unknown", "source_not_retained"] {
        assert!(
            view["replacement"]["blockers"]
                .as_array()
                .unwrap()
                .contains(&json!(blocker)),
            "{view}"
        );
    }
    assert_eq!(authority_state(&c, attempt).await, before);
    assert!(poll_slot(&c, 8).await.is_empty());
    let sibling = offered(&c, 4).await;
    assert_eq!(sibling.offered.lifecycle_binding.task_id, c.second_task);

    sqlx::query("UPDATE node_machine_reports SET received_at_ms=$2 WHERE node_id=$1")
        .bind(node)
        .bind((now - aq_machine_control::slot_availability::FRESH_MS) as i64)
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    assert!(read_candidate().await.is_none());
    post_report(machine_report(node, boot, now, [])).await;
    assert_eq!(read_candidate().await.as_ref(), Some(&candidate));

    let new_boot = Uuid::new_v4();
    register(&c, 8, Some(new_boot)).await;
    assert!(read_candidate().await.is_none());
    post_report(machine_report(node, new_boot, now, [])).await;
    candidate["report_boot_id"] = json!(new_boot);
    assert_eq!(read_candidate().await.as_ref(), Some(&candidate));

    let pool = &c.env.env.pool;
    let mut conn = pool.acquire().await.unwrap();
    let slots = aq_machine_control::slots::view_at(&mut conn, node, now)
        .await
        .unwrap();
    assert!(!slots.free(8));
    drop(conn);
    let stop = common::native_started::stop_request(&start);
    aq_server::profiled_execution::stopped::record(&c.env.env.state, &auth(&c).await, &stop)
        .await
        .unwrap();
    let view = read_attempt().await;
    assert_eq!(view["status"], "finished");
    assert_eq!(view["stop"]["kind"], "stopped");
    assert!(view.get("slot_recovery_candidate").is_none());

    // The legacy stop receipt cannot satisfy the phase-backed compute reuse proof.
    let mut conn = pool.acquire().await.unwrap();
    let slots = aq_machine_control::slots::view_at(&mut conn, node, now)
        .await
        .unwrap();
    assert!(!slots.free(8));
}

pub(super) fn machine_report(
    node: Uuid,
    boot: Uuid,
    now: u64,
    unavailable: impl IntoIterator<Item = u32>,
) -> aq_swarm::machine::MachineReport {
    let mut report: aq_swarm::machine::MachineReport = serde_json::from_str(include_str!(
        "../../../../../protocol/worker-machine/v1/fixtures/report-linux.json"
    ))
    .unwrap();
    report.observed_at_ms = now;
    report.sandbox_admission = None;
    report.slot_availability = Some(aq_dashboard_contract::SlotAvailabilityReport {
        recovery_incidents: Vec::new(),
        node_id: node,
        boot_id: boot,
        observed_at_ms: now,
        unavailable: unavailable
            .into_iter()
            .map(|slot| aq_dashboard_contract::UnavailableSlot {
                slot,
                code: "finishing_attempt".into(),
                since_ms: now - 1_000,
                identity: None,
            })
            .collect(),
    });
    report
}

#[tokio::test]
async fn held_slot_diagnosis_matches_published_slots_and_detects_reuse() {
    let c = setup().await;
    let pool = &c.env.env.pool;
    let node = c.env.env.node;
    let boot = c.request.identity.boot_id;
    let project = c.env.lineage.project_id;
    set_max_agents(&c, 8).await;
    register(&c, 8, None).await;
    c.mode.store(7, Ordering::SeqCst);

    let laptop = offered(&c, 8).await;
    let desktop = offered(&c, 4).await;
    let previous = &laptop.offered.offer.binding;
    assert_ne!(
        desktop.offered.offer.binding.attempt_id,
        previous.attempt_id
    );
    assert_eq!(offered(&c, 8).await.offered.offer.binding, *previous);
    assert_eq!(
        offered(&c, 4).await.offered.offer.binding,
        desktop.offered.offer.binding
    );

    aq_server::profiled_execution::cancellation::cancel(
        &c.env.env.state,
        previous.attempt_id,
        Uuid::new_v4(),
        "Release unused offer for slot reuse",
    )
    .await
    .unwrap();
    let replacement = offered(&c, 8).await;
    assert_ne!(
        replacement.offered.offer.binding.attempt_id,
        previous.attempt_id
    );

    sqlx::query("UPDATE nodes SET machine_key='slot-fixture',slot=1 WHERE id=$1")
        .bind(node)
        .execute(pool)
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp_millis() as u64;
    aq_swarm::machine::record(pool, node, &machine_report(node, boot, now, [4, 8]), now)
        .await
        .unwrap();

    for (offer, slot, reason) in [
        (&laptop, 8, "slot_reassigned"),
        (&desktop, 4, "receiver_unavailable"),
        (&replacement, 8, "receiver_unavailable"),
    ] {
        assert_recorded_slot(&c, offer, slot).await;
        let binding = &offer.offered.offer.binding;
        let request = serde_json::from_value(json!({
            "operation_id": Uuid::new_v4(), "target": {
                "machine_id": "slot-fixture", "node_id": node, "boot_id": boot, "slot": slot,
                "expected_attempt_id": binding.attempt_id,
                "expected_generation": binding.assignment_generation,
            }
        }))
        .unwrap();
        let mut tx = pool.begin().await.unwrap();
        let result = held_slot_diagnostics::request(&mut tx, c.env.actor, Some(project), request)
            .await
            .unwrap_or_else(|error| panic!("held-slot request returned {} ({})", error.0, error.1));
        assert_eq!(result["project_id"], json!(project));
        assert_eq!(result["reason"], reason, "{result}");
        tx.commit().await.unwrap();
    }
}

#[tokio::test]
async fn new_boot_accepts_old_boot_stop_evidence_while_lost_sibling_resolves_separately() {
    let mut c = setup().await;
    register(&c, 2, None).await;
    c.mode.store(7, Ordering::SeqCst);
    let first = offered(&c, 1).await;
    let second = offered(&c, 2).await;
    let start = super::lost::running_started(&mut c, &first).await;
    let b = super::lost::running(&mut c, &second).await;
    assert_stored_release(&c).await;
    register(&c, 2, Some(Uuid::new_v4())).await;
    let auth = auth(&c).await;
    let request = common::native_started::stop_request(&start);
    let receipt = aq_server::profiled_execution::stopped::record(&c.env.env.state, &auth, &request)
        .await
        .unwrap();
    assert_stored_release(&c).await;
    let again = aq_server::profiled_execution::stopped::record(&c.env.env.state, &auth, &request)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(receipt).unwrap(),
        serde_json::to_value(again).unwrap()
    );
    let before = authority_state(&c, start.binding.attempt_id).await;
    lost::release(&c.env.env.state, &auth, &super::lost::crash_request(b))
        .await
        .unwrap();
    assert_stored_release(&c).await;
    let after = authority_state(&c, start.binding.attempt_id).await;
    assert_eq!(before, after);
}

#[tokio::test]
async fn never_started_lapse_frees_only_that_slots_attempt() {
    let mut c = setup().await;
    register(&c, 2, None).await;
    c.mode.store(7, Ordering::SeqCst);
    let first = offered(&c, 1).await;
    let second = offered(&c, 2).await;
    let (_, _, prepare, _) = common::native_offer::prepare_request(&mut c, &first).await;
    let grant = aq_server::profiled_execution::initial_grant::prepare(
        &c.env.env.state,
        &auth(&c).await,
        &prepare,
        Uuid::new_v4(),
    )
    .await
    .unwrap();
    let b = super::lost::running(&mut c, &second).await;
    assert_stored_release(&c).await;
    let at = grant.original.grant.expires_at_ms as i64 + 1;
    c.env.env.state.clock =
        std::sync::Arc::new(move || chrono::DateTime::from_timestamp_millis(at).unwrap());
    aq_server::profiled_execution::closure::settlement::settle_and_release(
        &c.env.env.state,
        first.offered.offer.binding.attempt_id,
        None,
    )
    .await
    .unwrap();
    assert_stored_release(&c).await;
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let view = aq_machine_control::slots::view(&mut conn, c.env.env.node)
        .await
        .unwrap();
    assert!(view.free(1));
    assert!(!view.free(2));
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT holds_task FROM execution_attempts WHERE attempt_id=$1"
        )
        .bind(b)
        .fetch_one(&mut *conn)
        .await
        .unwrap()
    );
}

#[tokio::test]
async fn count_one_redelivers_its_full_reservation_and_admits_no_second_attempt() {
    let c = setup().await;
    register(&c, 2, None).await;
    set_max_agents(&c, 1).await;
    c.mode.store(7, Ordering::SeqCst);
    let first = offered(&c, 1).await;
    assert_eq!(
        offered(&c, 1).await.offered.offer.binding,
        first.offered.offer.binding
    );
    assert!(poll_slot(&c, 2).await.is_empty());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM execution_attempts WHERE node_id=$1")
            .bind(c.env.env.node)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap(),
        1
    );
}

/// One request of a slot's poll: the status and the offers it carried.
async fn poll_status(c: &Case, slot: u32) -> (u16, Vec<NativeOffer>) {
    let response = aq_server::build_worker_router(c.env.env.state.clone())
        .oneshot(
            axum::http::Request::post("/v1/worker/profiled/poll")
                .header("authorization", format!("Bearer {}", c.env.env.credential))
                .header("content-type", "application/json")
                .header("aq-node-slot", slot.to_string())
                .body(axum::body::Body::from(
                    serde_json::to_vec(&c.request).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    match decode_reply(&bytes) {
        Ok(ControlReply::Poll(page)) if status == 200 => (status, page.offers),
        _ => panic!("slot {slot}: {status} {}", String::from_utf8_lossy(&bytes)),
    }
}

/// Slot 2 assesses the head task before slot 1 publishes it, but reaches
/// claim_task after slot 1 drops its assembler. The new attempt count must
/// make the stale poll skip that task even if it finishes in the background.
#[tokio::test]
async fn a_slot_resuming_after_sibling_publication_skips_the_stale_first_attempt() {
    use aq_server::test_support::{ClaimPause, scheduling_decisions};
    use common::native_offer::assembled_in_slot;

    let mut c = setup().await;
    let mut decisions = scheduling_decisions(&mut c.env.env.state);
    let pause = ClaimPause::install(&mut c.env.env.state);
    set_max_agents(&c, 2).await;
    register(&c, 2, None).await;
    c.mode.store(7, Ordering::SeqCst);

    let winner = async {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            pause.assessed.notified(),
        )
        .await
        .unwrap();
        let first = offered(&c, 1).await;
        assembled_in_slot(&c, 1).await;
        pause.resume.notify_one();
        first.offered.offer.manifest.bindings.task_id
    };
    let (initial, first) = tokio::join!(poll_slot(&c, 2), winner);
    assembled_in_slot(&c, 2).await;
    assert_ne!(first, c.second_task);
    assert!(
        decisions()
            .iter()
            .any(|(task, reason)| *task == Some(first) && reason == "task_assembly_contention")
    );
    // Both publications must precede the next poll, even on a slow runner.
    let held: Vec<(i32, Uuid)> = sqlx::query_as(
        "SELECT s.slot,a.task_id FROM execution_attempts a
         JOIN execution_attempt_slots s USING (attempt_id)
         WHERE a.node_id=$1 AND a.holds_task ORDER BY s.slot",
    )
    .bind(c.env.env.node)
    .fetch_all(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(held, [(1, first), (2, c.second_task)]);
    let second = offered(&c, 2).await;
    assert_eq!(
        second.offered.offer.manifest.bindings.task_id,
        c.second_task
    );
    assert!(initial.len() <= 1);
    if let Some(offer) = initial.first() {
        assert_eq!(offer.offered.offer.binding, second.offered.offer.binding);
    }
    assert_recorded_slot(&c, &second, 2).await;
}

/// The live fault of 2026-11-17: the slots of one node poll at the same time.
/// No poll is refused (409) or told the node row is contended (503), each ready
/// task is offered to exactly one slot, and each slot is redelivered its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn eight_slots_of_one_node_poll_at_once_without_a_refused_or_contended_poll() {
    let mut fixture = setup().await;
    let mut decisions = aq_server::test_support::scheduling_decisions(&mut fixture.env.env.state);
    let c = std::sync::Arc::new(fixture);
    set_max_agents(&c, 8).await;
    register(&c, 8, None).await;
    c.mode.store(7, Ordering::SeqCst);
    let mut held = std::collections::BTreeMap::new();
    // An assembly outlives the poll that started it; the next polls deliver it.
    let mut observed = std::collections::BTreeSet::new();
    let mut rounds = 0;
    while held.len() < 2 || rounds < 30 {
        rounds += 1;
        observed.extend(decisions());
        assert!(
            rounds <= 400,
            "offers {held:?}, scheduling decisions {observed:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let polls = (1..=8u32).map(|slot| {
            let c = c.clone();
            tokio::spawn(async move { (slot, poll_status(&c, slot).await) })
        });
        for poll in polls.collect::<Vec<_>>() {
            let (slot, (status, offers)) = poll.await.unwrap();
            assert_eq!(status, 200, "slot {slot} was refused");
            assert!(offers.len() <= 1);
            for offer in offers {
                let attempt = offer.offered.offer.binding.attempt_id;
                assert_eq!(*held.entry(attempt).or_insert(slot), slot, "moved slot");
            }
        }
    }
    // The fixture's Graph lists two ready tasks: two slots hold one each.
    let slots = held.values().collect::<std::collections::BTreeSet<_>>();
    assert_eq!((held.len(), slots.len()), (2, 2), "{held:?}");
    let tasks: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT task_id) FROM execution_attempts WHERE node_id=$1 AND holds_task",
    )
    .bind(c.env.env.node)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(tasks, 2);
}

/// A ready task of a project that does not admit the polling node is no offer
/// and no refusal: the poll is a quiet success, as with nothing ready.
#[tokio::test]
async fn a_poll_with_nothing_this_node_may_take_is_a_quiet_success() {
    let c = setup().await;
    sqlx::query("UPDATE project_execution_bindings SET binding=binding||jsonb_build_object('allow_enrolled_nodes',false,'allowed_worker_groups','[]'::jsonb,'allowed_node_ids',jsonb_build_array($1::text))")
        .bind(Uuid::new_v4().to_string())
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    for _ in 0..3 {
        let (status, offers) = poll_status(&c, 1).await;
        assert_eq!((status, offers.len()), (200, 0));
    }
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_attempts")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(attempts, 0);
}
