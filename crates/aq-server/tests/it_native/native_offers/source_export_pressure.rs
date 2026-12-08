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
