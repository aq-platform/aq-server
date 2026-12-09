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

// a206 had execution=null and this exact source refusal since 2026-12-08
// 22:09:23Z. Retry used to return task_has_no_attempt even with no export
// operation for source.export.reconcile to target.
const A206_HELD_AT: i64 = 1_796_767_763_130;

async fn source_hold(c: &Case, recorded: i64) {
    sqlx::query("INSERT INTO task_offer_refusals(task_id,project_id,refusal,recorded_at_ms) VALUES($1,$2,$3,$4)")
        .bind(c.env.lineage.task_id).bind(c.env.lineage.project_id)
        .bind(json!({"code":"source_observation","reason":"export_unavailable"}))
        .bind(recorded).execute(&c.env.env.pool).await.unwrap();
}

async fn no_export_pressure(c: &Case) -> Value {
    let path = format!("/api/projects/{}/source-exports", c.env.lineage.project_id);
    let (status, shown) = owner(c, "GET", &path).await;
    assert_eq!(status, 200, "{shown}");
    assert_eq!(shown["holds"], json!([]));
    assert_eq!(shown["operations"], json!([]));
    assert_eq!(shown["source_exports"]["pending_rows"], 0);
    assert_eq!(shown["staging"]["held"], false);
    shown
}

#[tokio::test]
async fn a206_source_hold_is_reobserved_without_a_worker_or_export_operation() {
    use aq_server::agent_access::human::offer_waits::Sweep;
    let c = setup().await;
    source_hold(&c, A206_HELD_AT).await;
    let task = c.env.lineage.task_id;
    let work = super::holds::full_work(&c, task).await;
    assert!(work["execution"].is_null(), "{work}");
    assert_eq!(work["readiness"]["state"], "held", "{work}");
    let before = no_export_pressure(&c).await;
    Sweep::default().tick(&c.env.env.state).await.unwrap();
    assert!(
        aq_role_settings::refusals::shown(&c.env.env.pool, task)
            .await
            .is_none()
    );
    assert_eq!(super::holds::work(&c, task).await["state"], "ready");
    let after = no_export_pressure(&c).await;
    assert_eq!(before["source_exports"], after["source_exports"]);
    assert_eq!(before["staging"], after["staging"]);
}

#[tokio::test]
async fn a206_retry_reobserves_a_first_attempt_hold_and_replays_its_operation() {
    let mut c = setup().await;
    super::holds::owner_actions(&mut c).await;
    let task = c.env.lineage.task_id;
    let (_, refused) = super::holds::retry_with(&c, Uuid::new_v4(), None, false).await;
    assert_eq!(
        refused["data"]["reason"], "task_has_no_attempt",
        "{refused}"
    );
    // Explicit retry works even before the recurring 30-second interval.
    source_hold(&c, (c.env.env.state.clock)().timestamp_millis()).await;
    let operation = Uuid::new_v4();
    let (status, first) = super::holds::retry_with(&c, operation, None, false).await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["data"]["disposition"], "confirmed", "{first}");
    assert!(
        aq_role_settings::refusals::shown(&c.env.env.pool, task)
            .await
            .is_none()
    );
    // Replaying the operation cannot erase a new hold or run another probe.
    source_hold(&c, (c.env.env.state.clock)().timestamp_millis()).await;
    let (status, replay) = super::holds::retry_with(&c, operation, None, false).await;
    assert_eq!(status, 200, "{replay}");
    assert_eq!(first["data"], replay["data"]);
    assert!(
        aq_role_settings::refusals::shown(&c.env.env.pool, task)
            .await
            .is_some()
    );
    let attempts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(task)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(attempts, 0);
    no_export_pressure(&c).await;
}

#[tokio::test]
async fn source_reobservation_records_failure_and_waits_between_automatic_probes() {
    use aq_server::agent_access::human::offer_waits::Sweep;
    let mut c = setup().await;
    let task = c.env.lineage.task_id;
    let now = (c.env.env.state.clock)().timestamp_millis();
    source_hold(&c, now - 30_000).await;
    let runtime = c.env.env.state.source_retention.take();
    let mut sweep = Sweep::default();
    sweep.tick(&c.env.env.state).await.unwrap();
    let reason = aq_role_settings::refusals::shown(&c.env.env.pool, task)
        .await
        .unwrap();
    assert_eq!(reason["reason"], "git_service_unavailable");
    assert_eq!(reason["recorded_at_ms"], now);
    c.env.env.state.source_retention = runtime;
    // Recovery is not probed again until due; no real sleeps are needed.
    sweep.tick(&c.env.env.state).await.unwrap();
    sweep.tick(&c.env.env.state).await.unwrap();
    assert_eq!(
        aq_role_settings::refusals::shown(&c.env.env.pool, task).await,
        Some(reason)
    );
    c.env
        .env
        .time
        .fetch_add(30_000, std::sync::atomic::Ordering::SeqCst);
    sweep.tick(&c.env.env.state).await.unwrap();
    sweep.tick(&c.env.env.state).await.unwrap();
    assert!(
        aq_role_settings::refusals::shown(&c.env.env.pool, task)
            .await
            .is_none()
    );
}

#[tokio::test]
async fn source_retry_receipt_failure_rolls_back_the_observation_change() {
    let mut c = setup().await;
    super::holds::owner_actions(&mut c).await;
    let task = c.env.lineage.task_id;
    source_hold(&c, A206_HELD_AT).await;
    let before = aq_role_settings::refusals::shown(&c.env.env.pool, task).await;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_source_retry_receipt() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'fixture retry receipt failure'; END $$;
         CREATE TRIGGER refuse_source_retry_receipt BEFORE UPDATE ON dashboard_operations
         FOR EACH ROW WHEN (NEW.kind='task.retry' AND NEW.disposition='confirmed')
         EXECUTE FUNCTION refuse_source_retry_receipt()",
    )
    .execute(&c.env.env.pool)
    .await
    .unwrap();
    let operation = Uuid::new_v4();
    let (status, response) = super::holds::retry_with(&c, operation, None, false).await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["data"]["disposition"], "unknown", "{response}");
    assert_eq!(
        aq_role_settings::refusals::shown(&c.env.env.pool, task).await,
        before
    );
    let disposition: String =
        sqlx::query_scalar("SELECT disposition FROM dashboard_operations WHERE operation_id=$1")
            .bind(operation)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(disposition, "unknown");
}
