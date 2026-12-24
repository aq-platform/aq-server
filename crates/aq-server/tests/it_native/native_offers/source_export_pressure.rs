//! 2026-12-07 16:44 UTC: fifteen pending source exports for two commits, none
//! linked or journaled in Git, held their project's source-export metadata cap,
//! so worker polls skipped its ready tasks until the one-hour orphan age. The
//! supervisor reads the hold and recovers one exact operation; the project's
//! independent task is then offered and accepted. The project quota, staging
//! and the orphan age are the same before and after.
use crate::common::native_offer::{self, Case, poll, poll_offered, setup};
use aq_admission::{
    ArtifactRef, Digest, Text,
    control::{ControlReply, decode_reply},
};
use aq_server::profiled_execution::source_exports::Request;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

async fn owner(c: &Case, method: &str, path: &str) -> (u16, Value) {
    let response = aq_server::build_admin_router(c.env.env.state.clone())
        .oneshot(
            axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn offers(body: &Value) -> Vec<aq_admission::startup::NativeOffer> {
    let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(body).unwrap()).unwrap() else {
        panic!("{body}")
    };
    page.offers
}

/// The incident's reservations: the project's original requests for two other
/// commits, each charged a full bundle reservation, created minutes ago.
async fn seed(c: &Case, now: i64) -> Vec<Uuid> {
    let pool = &c.env.env.pool;
    let project = c.env.lineage.project_id;
    let (revision, binding): (i64, Value) = sqlx::query_as(
        "SELECT revision,binding FROM project_execution_bindings WHERE project_id=$1",
    )
    .bind(project)
    .fetch_one(pool)
    .await
    .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let mut seeded = vec![];
    for i in 0..15 {
        let operation = Uuid::new_v4();
        let commit = if i % 2 == 0 { "c" } else { "d" };
        let request = Request {
            schema_version: 1,
            operation_id: operation,
            project_id: project,
            project_revision: revision as u64,
            repository_id: binding["repository_id"].as_str().unwrap().parse().unwrap(),
            logical_identity: "synthetic-native-repository".into(),
            binding_generation: binding["repository_binding_generation"].as_u64().unwrap(),
            base: aq_worker_protocol::ObjectId {
                algorithm: aq_worker_protocol::ObjectAlgorithm::Sha1,
                hex: commit.repeat(40),
            },
            source_retention_handle: Uuid::new_v4(),
            source_observation: ArtifactRef {
                id: Text::new(format!("aq.source-admission-observation/{commit}")).unwrap(),
                version: Text::new("1").unwrap(),
                digest: Digest::of(commit.as_bytes()),
            },
        };
        let encoded = request.encode().unwrap();
        aq_history_caps::insert_export(
            &mut conn,
            (operation, project),
            (&encoded.bytes, encoded.digest.as_str()),
            (2_097_152, now - 420_000 + i * 8_000),
        )
        .await
        .unwrap();
        seeded.push(operation);
    }
    seeded
}

async fn states(c: &Case, seeded: &[Uuid]) -> Vec<(String, i64)> {
    sqlx::query_as("SELECT state,count(*) FROM profiled_source_exports WHERE operation_id=ANY($1) GROUP BY state ORDER BY state")
        .bind(seeded)
        .fetch_all(&c.env.env.pool)
        .await
        .unwrap()
}

// Make the recovery probe due without aging the fixture's node inventory.
async fn refresh_inspection_holds(c: &Case) {
    sqlx::query("UPDATE task_offer_refusals SET recorded_at_ms=recorded_at_ms-30000 WHERE refusal->>'reason'='retention_inspection_unavailable'")
        .execute(&c.env.env.pool).await.unwrap();
    let mut sweep = aq_server::agent_access::human::offer_waits::Sweep::default();
    sweep.tick(&c.env.env.state).await.unwrap();
}

#[tokio::test]
async fn slow_retention_inspection_during_assembly_uses_configured_bounded_budget() {
    use std::{sync::atomic::Ordering, time::Duration};
    let c = setup().await;
    c.mode
        .store(native_offer::SLOW_FINAL_INSPECTION, Ordering::SeqCst);
    let (_, body) = poll(&c).await;
    assert!(offers(&body).is_empty());
    c.observation_entered.acquire().await.unwrap().forget();
    // Only the peer response is held here; all fixture database setup is done.
    // Simulate a six-second Git queue without adding a real sleep to CI.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    tokio::task::yield_now().await;
    c.observation_resume.add_permits(1);
    native_offer::assembled(&c).await;
    assert_eq!(
        c.export_journal
            .inspection_deadline_ms
            .load(Ordering::SeqCst),
        20_000
    );
    let (_, body) = poll(&c).await;
    let page = offers(&body);
    assert_eq!(page.len(), 1, "{body}");
    assert_eq!(
        page[0].offered.offer.manifest.bindings.task_id,
        c.env.lineage.task_id
    );
    assert_eq!(c.export_journal.counts(), (1, 1, 1));
    assert!(
        aq_role_settings::refusals::shown(&c.env.env.pool, c.env.lineage.task_id)
            .await
            .is_none()
    );
}

#[tokio::test]
async fn stalled_retention_inspection_holds_exact_handle_across_hourly_reaping() {
    use std::{sync::atomic::Ordering, time::Duration};
    for mode in [
        native_offer::STALLED_INITIAL_INSPECTION,
        native_offer::STALLED_FINAL_INSPECTION,
    ] {
        let mut c = setup().await;
        super::holds::owner_actions(&mut c).await;
        let task = c.env.lineage.task_id;
        let pool = &c.env.env.pool;
        c.mode.store(mode, Ordering::SeqCst);
        let (_, body) = poll(&c).await;
        assert!(offers(&body).is_empty());
        c.observation_entered.acquire().await.unwrap().forget();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(21)).await;
        tokio::time::resume();
        tokio::task::yield_now().await;
        // Finish the cancelled peer response; it must not authorize an offer.
        c.observation_resume.add_permits(1);
        native_offer::assembled(&c).await;
        let hold = aq_role_settings::refusals::shown(pool, task).await.unwrap();
        assert_eq!(hold["reason"], "retention_inspection_unavailable", "{hold}");
        assert!(
            hold["message"]
                .as_str()
                .unwrap()
                .contains("retention.inspect")
        );
        let operation: Uuid =
            sqlx::query_scalar("SELECT operation_id FROM profiled_source_exports")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(hold["git_operation_id"], json!(operation));
        let state: String = sqlx::query_scalar("SELECT state FROM profiled_source_exports")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(
            state,
            if mode == native_offer::STALLED_INITIAL_INSPECTION {
                "pending"
            } else {
                "verified"
            }
        );
        // Repeated failures of the exact probe do not unlock assembly. The
        // hourly reaper may release quota once; it must not create a new cycle.
        c.mode.store(17, Ordering::SeqCst);
        for hour in 1..=2 {
            let now = c.env.env.time.fetch_add(3_600_001 * hour, Ordering::SeqCst);
            aq_server::profiled_execution::source_exports::orphans::reconcile(
                &c.env.env.state,
                false,
                "reaper",
            )
            .await
            .unwrap();
            c.env.env.time.store(now, Ordering::SeqCst);
            let state: String = sqlx::query_scalar("SELECT state FROM profiled_source_exports")
                .fetch_one(pool)
                .await
                .unwrap();
            assert_eq!(state, "released");
            refresh_inspection_holds(&c).await;
            let (_, body) = poll(&c).await;
            assert!(offers(&body).is_empty(), "{body}");
            native_offer::assembled(&c).await;
            assert_eq!(c.export_journal.counts(), (1, 1, 1));
            assert_eq!(
                aq_role_settings::refusals::shown(pool, task).await.unwrap()["git_operation_id"],
                json!(operation)
            );
        }
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM profiled_source_exports")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
        #[cfg(feature = "supervisor_full_access")]
        {
            // The owner can explicitly request one recheck if a reaped handle
            // can no longer recover. This must not reserve anything by itself.
            let token =
                crate::common::supervisor::supervisor_token(&c.env.env.state, pool, None).await;
            let request = json!({"operation_id":Uuid::new_v4(),"params":{
                "project_id":c.env.lineage.project_id,"task_id":task,"expected_version":"1"}});
            let retry = super::holds::supervisor_command(&c, &token, "task.retry", &request).await;
            assert_eq!(retry["data"]["disposition"], "confirmed", "{retry}");
            assert!(
                aq_role_settings::refusals::shown(pool, task)
                    .await
                    .is_none()
            );
            assert_eq!(c.export_journal.counts(), (1, 1, 1));
        }
        c.mode.store(0, Ordering::SeqCst);
        refresh_inspection_holds(&c).await;
        assert!(
            aq_role_settings::refusals::shown(pool, task)
                .await
                .is_none()
        );
        let (_, body) = poll_offered(&c).await;
        assert_eq!(offers(&body).len(), 1, "{body}");
    }
}

#[tokio::test]
async fn journaled_export_deadline_and_inspection_replay_admit_two_same_base_tasks() {
    use super::node_slots::{offered, poll_slot, register};
    use aq_role_settings::refusals::{self, SourceFailure};
    use std::{sync::Arc, sync::atomic::Ordering, time::Duration};

    let mut c = setup().await;
    let pool = c.env.env.pool.clone();
    let project = c.env.lineage.project_id;
    let task = c.env.lineage.task_id;
    let path = format!("/api/projects/{project}/source-exports");
    sqlx::query("UPDATE worker_settings SET max_agents=2 WHERE kind='node' AND id=$1")
        .bind(c.env.env.node.to_string())
        .execute(&pool)
        .await
        .unwrap();
    register(&c, 2, None).await;
    let mut config = c
        .env
        .env
        .state
        .source_retention
        .as_ref()
        .unwrap()
        .config
        .clone();
    config.bulk_concurrency = 2;
    config.git_deadline_ms = 120_000;
    c.env.env.state.source_retention = Some(Arc::new(
        aq_server::source_retention::Runtime::new(config).unwrap(),
    ));
    c.mode.store(7, Ordering::SeqCst);
    c.export_journal.deadlines.store(1, Ordering::SeqCst);
    c.export_journal
        .fail_inspection_after
        .store(1, Ordering::SeqCst);

    // Git has journaled the intent, but has yet to answer the owning poll.
    let (first, entered) = tokio::join!(
        poll_slot(&c, 1),
        tokio::time::timeout(Duration::from_secs(10), c.observation_entered.acquire()),
    );
    assert!(first.is_empty());
    entered.unwrap().unwrap().forget();
    let claim = aq_machine_control::offer_assembly::current(project, task).unwrap();
    assert_eq!(claim.stage, "source export verification");
    let (_, live) = owner(&c, "GET", &path).await;
    let current = &live["operations"][0];
    let operation: Uuid = serde_json::from_value(current["operation_id"].clone()).unwrap();
    assert_eq!(current["live_owner"], true);
    assert_eq!(current["action"], "wait_for_live_owner");
    assert_eq!(current["linked"], false);
    assert_eq!(current["reserved_bytes"], 2_097_152);
    assert_eq!(c.export_journal.show(operation)["status"], "pending");
    let reconcile = format!("{path}/{operation}/reconcile");
    assert_eq!(
        owner(&c, "POST", &reconcile).await.1["outcome"],
        "preserved_live_owner"
    );
    assert!(poll_slot(&c, 2).await.is_empty());
    native_offer::assembled_in_slot(&c, 2).await;
    assert_eq!(c.export_journal.counts(), (1, 1, 0));

    c.mode.store(0, Ordering::SeqCst);
    c.observation_resume.add_permits(1);
    native_offer::assembled_in_slot(&c, 1).await;
    let first_refusal = refusals::shown(&pool, task).await.unwrap();
    assert_eq!(
        first_refusal["reason"],
        json!(SourceFailure::ExportUnavailable)
    );
    let (_, after_deadline) = owner(&c, "GET", &path).await;
    let intent = c.export_journal.show(operation);
    assert_eq!(intent["status"], "pending");
    assert_eq!(intent["phase"], "intent");
    assert_eq!(intent["payload"]["operation"], "artifact.export");

    // The next poll resumes the same intent. Git completes, but the first
    // export-retention read is unavailable. A completed Git replay must return
    // the original receipt without rebuilding the files.
    assert!(poll_slot(&c, 1).await.is_empty());
    native_offer::assembled_in_slot(&c, 1).await;
    let (_, after_inspection) = owner(&c, "GET", &path).await;
    eprintln!(
        "claim={} poll={} operation={operation} stage={} deadline_ms={} Git=pending/intent refusal={}\nfirst deadline: {after_deadline}\nsecond refusal: {after_inspection}",
        claim.claim_id,
        claim.poll_operation_id,
        claim.stage,
        c.export_journal.deadline_ms(operation),
        first_refusal["reason"],
    );
    for (read, status) in [
        (&after_deadline, "pending"),
        (&after_inspection, "complete"),
    ] {
        assert_eq!(read["source_exports"]["pending_rows"], 1, "{read}");
        assert_eq!(
            read["operations"][0]["operation_id"],
            json!(operation),
            "{read}"
        );
        assert_eq!(read["operations"][0]["git"]["status"], status, "{read}");
        assert_eq!(read["operations"][0]["action"], "reconcile", "{read}");
        assert_eq!(read["operations"][0]["linked"], false, "{read}");
        assert_eq!(read["settled_operations"], json!([]), "{read}");
        assert_eq!(read["staging"]["used_bytes"], 2_097_152, "{read}");
    }
    assert_eq!(claim.git_operation_id, Some(operation));
    assert_eq!(c.export_journal.deadline_ms(operation), 120_000);
    assert_eq!(c.export_journal.counts(), (1, 2, 1));
    let completed = c.export_journal.show(operation);
    assert_eq!(completed["payload"], intent["payload"]);

    refresh_inspection_holds(&c).await;
    // Let verification finalize, then lose the separate publication inspection.
    // The verified row can be reused without another artifact.export call.
    c.export_journal
        .fail_inspection_after
        .store(2, Ordering::SeqCst);
    assert!(poll_slot(&c, 1).await.is_empty());
    native_offer::assembled_in_slot(&c, 1).await;
    assert_eq!(states(&c, &[operation]).await, [("verified".into(), 1)]);
    assert_eq!(c.export_journal.counts(), (1, 3, 1));
    assert_eq!(c.export_journal.show(operation), completed);

    refresh_inspection_holds(&c).await;
    c.mode.store(7, Ordering::SeqCst);
    let (first, second) = tokio::join!(offered(&c, 1), offered(&c, 2));
    let mut tasks = vec![];
    for offer in [first, second] {
        tasks.push(offer.offered.offer.manifest.bindings.task_id);
        super::lost::running_started(&mut c, &offer).await;
    }
    assert!(tasks.contains(&task) && tasks.contains(&c.second_task));
    let linked: Vec<(Uuid, String, Uuid)> = sqlx::query_as(
        "SELECT e.operation_id,convert_from(e.request_bytes,'UTF8')::jsonb#>>'{base,hex}',s.operation_id
         FROM profiled_source_exports e JOIN profiled_launch_source_exports l USING(operation_id)
         JOIN profiled_started_receipts s USING(attempt_id) WHERE e.state='verified'
         ORDER BY e.operation_id"
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(linked.len(), 2, "{linked:?}");
    assert!(linked.iter().any(|(id, _, _)| *id == operation));
    assert!(linked.iter().all(|(_, base, _)| *base == "a".repeat(40)));
    assert_eq!(c.export_journal.counts(), (2, 4, 2));
    let (_, settled) = owner(&c, "GET", &path).await;
    assert_eq!(settled["source_exports"]["rows"], 2, "{settled}");
    assert_eq!(settled["source_exports"]["pending_rows"], 0, "{settled}");
    assert_eq!(settled["settled_operations"], json!([]), "{settled}");
    eprintln!("linked export and Started operation receipts: {linked:?}");
    c.env.env.time.fetch_add(3_600_001, Ordering::SeqCst);
    let reaped = aq_server::profiled_execution::source_exports::orphans::reconcile(
        &c.env.env.state,
        false,
        "reaper",
    )
    .await
    .unwrap();
    assert_eq!(reaped["items"], json!([]), "{reaped}");
}

// Pause the second retention read, after verification and before publication.
// The clock can cross either the offer deadline or the inspection's own expiry.
async fn expire_during_publication_inspection(c: &Case, elapsed: i64) -> Uuid {
    use std::{sync::atomic::Ordering, time::Duration};

    c.mode.store(13, Ordering::SeqCst);
    let expire = async {
        tokio::time::timeout(Duration::from_secs(10), c.observation_entered.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        let operation: Uuid = sqlx::query_scalar(
            "SELECT operation_id FROM profiled_source_exports WHERE state='verified'",
        )
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
        c.mode.store(0, Ordering::SeqCst);
        c.env.env.time.fetch_add(elapsed, Ordering::SeqCst);
        c.observation_resume.add_permits(1);
        operation
    };
    let ((status, page), operation) = tokio::join!(poll(c), expire);
    assert_eq!(status, 200, "{page}");
    assert!(offers(&page).is_empty());
    native_offer::assembled(c).await;
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_attempts")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(attempts, 0);
    assert_eq!(states(c, &[operation]).await, [("verified".into(), 1)]);
    assert_eq!(c.export_journal.counts(), (1, 1, 1));
    operation
}

#[tokio::test]
async fn expired_publication_inspection_keeps_the_verified_export_without_issuing_an_offer() {
    use aq_role_settings::refusals::{self, SourceFailure};

    let c = setup().await;
    expire_during_publication_inspection(&c, 30_000).await;
    let refusal = refusals::shown(&c.env.env.pool, c.env.lineage.task_id)
        .await
        .unwrap();
    assert_eq!(refusal["reason"], json!(SourceFailure::ExportUnavailable));
}

#[tokio::test]
async fn offer_deadline_during_fresh_inspection_reuses_the_export_with_new_inventory() {
    let mut c = setup().await;
    let pool = c.env.env.pool.clone();
    let node = c.env.env.node;
    let inventory = |snapshot: Value| {
        sqlx::query("UPDATE intelligence_node_snapshots SET snapshot=$2 WHERE node_id=$1")
            .bind(node)
            .bind(snapshot)
            .execute(&pool)
    };
    // Expire just the inventory inside the five-second Git read budget.
    let mut snapshot = c.env.input.node.clone();
    snapshot.expires_at_ms = snapshot.observed_at_ms + 3_000;
    inventory(json!(snapshot)).await.unwrap();
    let operation = expire_during_publication_inspection(&c, 3_000).await;

    snapshot.observed_at_ms = snapshot.expires_at_ms;
    snapshot.expires_at_ms = snapshot.observed_at_ms + 30_000;
    for credential in &mut snapshot.credential_bindings {
        credential.observed_at_ms = snapshot.observed_at_ms;
        credential.expires_at_ms = snapshot.expires_at_ms;
    }
    inventory(json!(snapshot)).await.unwrap();
    c.request.operation_id = Uuid::new_v4();
    let offer = super::node_slots::offered(&c, 1).await;
    let attempt = super::lost::running(&mut c, &offer).await;
    let linked: Uuid = sqlx::query_scalar(
        "SELECT operation_id FROM profiled_launch_source_exports WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(linked, operation);
    assert_eq!(c.export_journal.counts(), (1, 1, 1));
}

#[tokio::test]
async fn a_changed_source_pin_leaves_the_old_uncertain_operation_unlinked() {
    use std::{sync::atomic::Ordering, time::Duration};

    let mut c = setup().await;
    let pool = c.env.env.pool.clone();
    let project = c.env.lineage.project_id;
    let path = format!("/api/projects/{project}/source-exports");
    c.export_journal.deadlines.store(1, Ordering::SeqCst);
    let (first, entered) = tokio::join!(
        poll(&c),
        tokio::time::timeout(Duration::from_secs(10), c.observation_entered.acquire()),
    );
    assert_eq!(first.0, 200);
    assert!(offers(&first.1).is_empty(), "{:?}", first.1);
    entered.unwrap().unwrap().forget();
    let (_, live) = owner(&c, "GET", &path).await;
    let original: Uuid =
        serde_json::from_value(live["operations"][0]["operation_id"].clone()).unwrap();
    assert_eq!(live["operations"][0]["base"], "a".repeat(40));
    c.observation_resume.add_permits(1);
    native_offer::assembled(&c).await;

    let changed = "d".repeat(40);
    let new_pin = c.pin_source(changed.clone()).await;
    let offer = super::node_slots::offered(&c, 1).await;
    let attempt = super::lost::running(&mut c, &offer).await;
    let (linked, request): (Uuid, Value) = sqlx::query_as(
        "SELECT operation_id,convert_from(request_bytes,'UTF8')::jsonb
         FROM profiled_source_exports JOIN profiled_launch_source_exports USING(operation_id)
         WHERE attempt_id=$1 AND state='verified'",
    )
    .bind(attempt)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_ne!(linked, original);
    assert_eq!(request["base"]["hex"], changed);
    assert_eq!(request["source_retention_handle"], json!(new_pin));
    assert_eq!(states(&c, &[original]).await, [("pending".into(), 1)]);
    assert_eq!(c.export_journal.show(original)["status"], "pending");
    assert_eq!(c.export_journal.counts(), (2, 2, 1));
}

#[tokio::test]
async fn a_project_held_by_pending_exports_recovers_one_exact_operation_and_offers_independent_work()
 {
    let c = setup().await;
    let pool = c.env.env.pool.clone();
    let project = c.env.lineage.project_id;
    // Staging was not the limit in the incident; it stays fixed for the whole test.
    crate::common::set_source_limits(&pool, 67_108_864, 1_048_576).await;
    let now = (c.env.env.state.clock)().timestamp_millis();
    let seeded = seed(&c, now).await;

    let (status, body) = poll(&c).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        offers(&body).is_empty(),
        "the held project is skipped: {body}"
    );
    native_offer::assembled(&c).await;

    let path = format!("/api/projects/{project}/source-exports");
    let (status, before) = owner(&c, "GET", &path).await;
    assert_eq!(status, 200, "{before}");
    let hold = before["holds"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["kind"] == "source_exports")
        .unwrap_or_else(|| panic!("{before}"));
    assert_eq!(
        (&hold["scope"], &hold["scope_id"], &hold["unit"]),
        (&json!("project"), &json!(project), &json!("bytes")),
        "{before}"
    );
    assert_eq!(hold["limit"], 67_108_864, "the cap is unchanged");
    assert_eq!(before["source_exports"]["pending_rows"], 15);
    assert_eq!(
        before["source_exports"]["pending_reserved_bytes"],
        15 * 2_097_152
    );
    assert_eq!(
        before["orphan_age_ms"], 3_600_000,
        "the orphan age is unchanged"
    );
    let operations = before["operations"].as_array().unwrap();
    assert_eq!(operations.len(), 15);
    for (operation, id) in operations.iter().zip(&seeded) {
        assert_eq!(operation["operation_id"], json!(id), "oldest first");
        assert_eq!(operation["live_owner"], false);
        assert_eq!(operation["linked"], false);
        assert_eq!(operation["git"]["status"], "not_journaled");
        assert_eq!(operation["action"], "reconcile");
        assert_eq!(operation["reserved_bytes"], 2_097_152);
        let created = operation["created_at_ms"].as_i64().unwrap();
        assert_eq!(operation["age_ms"], now - created);
        assert_eq!(operation["orphan_release_at_ms"], created + 3_600_000);
    }

    let reconcile = format!("{path}/{}/reconcile", seeded[0]);
    let (status, done) = owner(&c, "POST", &reconcile).await;
    assert_eq!(status, 200, "{done}");
    assert_eq!(done["outcome"], "verified", "{done}");
    assert_eq!(done["operation_id"], json!(seeded[0]));
    assert_eq!(done["holds_after"], json!([]), "{done}");
    assert_eq!(
        states(&c, &seeded).await,
        vec![("pending".into(), 14), ("verified".into(), 1)],
        "the exact operation is verified and nothing is released"
    );
    let (status, again) = owner(&c, "POST", &reconcile).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(
        (&again["outcome"], &again["state"]),
        (&json!("unchanged"), &json!("verified"))
    );
    let elsewhere = format!(
        "/api/projects/{}/source-exports/{}/reconcile",
        Uuid::new_v4(),
        seeded[1]
    );
    assert_eq!(owner(&c, "POST", &elsewhere).await.0, 404);

    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let mut offered = offers(&body);
    assert_eq!(offered.len(), 1, "{body}");
    let offer = offered.remove(0);
    assert_eq!(offer.offered.offer.manifest.bindings.project_id, project);
    native_offer::accept(&c, &native_offer::acceptance(&c, &offer)).await;
    assert_eq!(
        states(&c, &seeded).await,
        vec![("pending".into(), 14), ("verified".into(), 1)],
        "the other reservations are untouched"
    );
}

/// The offer reached the export insert after retaining its source observation.
/// A sequence survives rollback so an earlier refusal cannot pass this test.
#[tokio::test]
async fn refused_export_does_not_leave_an_unattached_source_observation() {
    let c = setup().await;
    let pool = &c.env.env.pool;
    sqlx::raw_sql("CREATE SEQUENCE refused_export_probe;
        CREATE FUNCTION refuse_export_insert() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM nextval('refused_export_probe'); RAISE EXCEPTION 'fixture export refusal'; END $$;
        CREATE TRIGGER refuse_export_insert BEFORE INSERT ON profiled_source_exports
        FOR EACH ROW EXECUTE FUNCTION refuse_export_insert()").execute(pool).await.unwrap();
    let observations = || {
        sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM admission_artifacts WHERE owner_key=$1 AND owner_kind='source_retention' AND descriptor->>'kind'='context'"
    ).bind(c.env.lineage.project_id.to_string()).fetch_one(pool)
    };
    let before = observations().await.unwrap();
    let _ = poll(&c).await;
    native_offer::assembled(&c).await;
    let reached: bool = sqlx::query_scalar("SELECT is_called FROM refused_export_probe")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(reached, "fixture must refuse a real export reservation");
    assert_eq!(observations().await.unwrap(), before);
}

#[tokio::test]
async fn a_verified_export_survives_assembly_refusals_and_an_ungranted_offer() {
    use std::sync::atomic::Ordering;

    let mut c = setup().await;
    let pool = c.env.env.pool.clone();
    let task = c.env.lineage.task_id;
    // The first failure happens after the export was verified. The next poll
    // must read that verified row to reach the final inspection in mode 17.
    let mut operation = None;
    let clock = &c.env.env.time;
    for (mode, code, stage) in [
        (
            native_offer::GIT_BUSY_AFTER_EXPORT,
            "source_git_read_busy",
            "source recheck",
        ),
        (
            17,
            "source_retention_inspection_unavailable",
            "retained source inspection",
        ),
        (
            native_offer::EXPIRE_EXPORT_INSPECTION,
            "source_export_unavailable",
            "retained source inspection",
        ),
    ] {
        let started = clock.load(Ordering::SeqCst);
        c.mode.store(mode, Ordering::SeqCst);
        let (status, body) = poll(&c).await;
        assert_eq!(status, 200, "{body}");
        assert!(offers(&body).is_empty(), "{body}");
        native_offer::assembled(&c).await;
        if mode == native_offer::EXPIRE_EXPORT_INSPECTION {
            // Restore the inventory's fixture clock for the next offer.
            assert_eq!(clock.swap(started, Ordering::SeqCst), started + 30_000);
        }

        let readiness = super::holds::work(&c, task).await;
        let refusal = readiness["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .find(|reason| reason["source_code"] == code)
            .unwrap_or_else(|| panic!("{readiness}"));
        assert_eq!(refusal["stage"], stage);
        assert!(
            refusal["claim_id"]
                .as_str()
                .unwrap()
                .parse::<Uuid>()
                .is_ok()
        );

        let rows: Vec<(Uuid, String, i64)> =
            sqlx::query_as("SELECT operation_id,state,charged_bytes FROM profiled_source_exports")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let (id, state, charged) = &rows[0];
        assert_eq!(state, "verified");
        assert!(*charged > 0);
        assert_eq!(*operation.get_or_insert(*id), *id);
        c.mode.store(0, Ordering::SeqCst);
        refresh_inspection_holds(&c).await;
    }

    c.mode.store(0, Ordering::SeqCst);
    let first = offers(&poll_offered(&c).await.1).remove(0);
    let first_attempt = first.offered.offer.binding.attempt_id;
    aq_server::profiled_execution::cancellation::cancel(
        &c.env.env.state,
        first_attempt,
        Uuid::new_v4(),
        "Close the ungranted offer",
    )
    .await
    .unwrap();
    let next = offers(&poll_offered(&c).await.1).remove(0);
    let next_attempt = next.offered.offer.binding.attempt_id;
    assert_ne!(first_attempt, next_attempt);
    let started = super::lost::running_started(&mut c, &next).await;
    assert_eq!(started.binding.attempt_id, next_attempt);

    let linked: Vec<Uuid> =
        sqlx::query_scalar("SELECT operation_id FROM profiled_launch_source_exports")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(linked, [operation.unwrap(); 2]);
    let exports: i64 = sqlx::query_scalar("SELECT count(*) FROM profiled_source_exports")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(exports, 1);

    // The running attempt protects its linked export from settled-export cleanup.
    c.env.env.time.fetch_add(3_600_000, Ordering::SeqCst);
    let reaped = aq_server::profiled_execution::source_exports::orphans::reconcile(
        &c.env.env.state,
        false,
        "reaper",
    )
    .await
    .unwrap();
    assert_eq!(reaped["items"], json!([]), "{reaped}");
    let state: String = sqlx::query_scalar("SELECT state FROM profiled_source_exports")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "verified");
}

/// a206 was held at 22:09:23Z; 6bb00370 hit the same failure on creation at
/// 22:21:51Z, 748 seconds later. Neither had a pending export to reconcile.
#[tokio::test]
async fn stale_source_holds_a206_and_6bb00370_are_reobserved_without_workers() {
    use aq_role_settings::refusals::{self, OfferRefusal, RefusedTask, SourceFailure};
    use std::sync::atomic::Ordering;
    let c = setup().await;
    let (state, pool) = (&c.env.env.state, &c.env.env.pool);
    let (a206, refile) = (c.env.lineage.task_id, c.second_task);
    let now = (state.clock)().timestamp_millis();
    for (task, recorded) in [(a206, now - 748_000), (refile, now)] {
        refusals::record(
            pool,
            RefusedTask {
                task,
                project: c.env.lineage.project_id,
            },
            &OfferRefusal::SourceObservation {
                reason: SourceFailure::ExportUnavailable,
                claim_id: None,
                stage: None,
                git_operation_id: None,
                git_refusal: None,
            },
            recorded,
        )
        .await;
    }
    let mut sweep = aq_server::agent_access::human::offer_waits::Sweep::default();
    sweep.tick(state).await.unwrap();
    assert!(refusals::shown(pool, a206).await.is_none());
    assert!(
        refusals::shown(pool, refile).await.is_some(),
        "new failures respect the retry interval"
    );
    c.env.env.time.fetch_add(29_999, Ordering::SeqCst);
    sweep.tick(state).await.unwrap(); // wrap the cursor
    sweep.tick(state).await.unwrap();
    assert!(refusals::shown(pool, refile).await.is_some());
    c.env.env.time.fetch_add(1, Ordering::SeqCst);
    sweep.tick(state).await.unwrap();
    sweep.tick(state).await.unwrap();
    assert!(
        refusals::shown(pool, refile).await.is_none(),
        "creation-time hold recovers at 30s"
    );
    for table in ["profiled_source_exports", "execution_attempts"] {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(&format!("SELECT count(*) FROM {table}"))
                .fetch_one(pool)
                .await
                .unwrap(),
            0,
            "readiness does not reserve or launch"
        );
    }
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn source_capacity_at_creation_records_no_reservation_and_retry_is_idempotent() {
    use aq_role_settings::refusals;
    let mut c = setup().await;
    super::holds::owner_actions(&mut c).await;
    let (state, pool) = (&c.env.env.state, &c.env.env.pool);
    let task = c.env.lineage.task_id;
    let project = c.env.lineage.project_id;
    let runtime = state.source_retention.as_ref().unwrap();
    let slots = runtime.bulk().available_permits();
    let busy = runtime.bulk().acquire_many(slots as u32).await.unwrap();
    let (status, body) = poll(&c).await;
    assert_eq!(status, 200, "{body}");
    assert!(offers(&body).is_empty());
    let reason = refusals::shown(pool, task).await.unwrap();
    assert_eq!(reason["reason"], "export_capacity_busy", "{reason}");
    let path = format!("/api/projects/{project}/source-exports");
    let (status, exports) = owner(&c, "GET", &path).await;
    assert_eq!(status, 200, "{exports}");
    assert_eq!(exports["holds"], json!([]));
    assert_eq!(exports["operations"], json!([]));
    assert_eq!(exports["source_exports"]["pending_rows"], 0);
    let operation = Uuid::new_v4();
    // Force a fresh read while the queued assembler is still waiting for capacity.
    let token = crate::common::supervisor::supervisor_token(state, pool, None).await;
    let request = json!({"operation_id":operation,"params":{"project_id":project,
        "task_id":task,"expected_version":"1"}});
    let first = super::holds::supervisor_command(&c, &token, "task.retry", &request).await;
    assert_eq!(first["data"]["disposition"], "confirmed", "{first}");
    assert_eq!(
        refusals::shown(pool, task).await.unwrap()["reason"],
        "export_capacity_busy"
    );
    // Reintroducing a later failure proves replay cannot act on a new hold.
    use aq_role_settings::refusals::{OfferRefusal, RefusedTask, SourceFailure};
    refusals::record(
        pool,
        RefusedTask { task, project },
        &OfferRefusal::SourceObservation {
            reason: SourceFailure::ExportUnavailable,
            claim_id: None,
            stage: None,
            git_operation_id: None,
            git_refusal: None,
        },
        (state.clock)().timestamp_millis(),
    )
    .await;
    let replay = super::holds::supervisor_command(&c, &token, "task.retry", &request).await;
    assert_eq!(replay["data"], first["data"]);
    assert!(
        refusals::shown(pool, task).await.is_some(),
        "replay preserves later observations"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM profiled_source_exports")
            .fetch_one(pool)
            .await
            .unwrap(),
        0
    );
    drop(busy);
    native_offer::assembled(&c).await;
}
