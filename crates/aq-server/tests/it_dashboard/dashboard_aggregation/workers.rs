use super::*;

/// Owner decision 2026-12-09: an offline worker is no attention entry, with or
/// without recorded work; the workers read still reports it offline.
#[tokio::test]
async fn offline_workers_are_not_attention_and_stay_on_the_workers_read() {
    use serde_json::json;
    use std::sync::Arc;
    let mut f = common::profiled::fixture().await;
    common::profiled::insert(&f).await;
    let pool = f.db.pool().await;
    sqlx::query(
        "UPDATE nodes SET last_seen_at=to_timestamp($2::double precision/1000) WHERE id=$1",
    )
    .bind(f.node.node_id)
    .bind((common::profiled::NOW - 61_000) as i64)
    .execute(&pool)
    .await
    .unwrap();
    // An offline worker with no recorded work, too.
    let idle = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at,last_seen_at) VALUES($1,'idle',$2,'1',1,to_timestamp(0),to_timestamp(0))")
        .bind(idle)
        .bind(idle.to_string())
        .execute(&pool)
        .await
        .unwrap();
    let mut config = (*f.state.config).clone();
    config.workers.offline_after_secs = 60;
    f.state.config = Arc::new(config);
    let app = aq_server::build_admin_router(f.state.clone());
    for path in [
        "/api/v1/overview".to_owned(),
        format!(
            "/api/v1/overview?scope=project:{}",
            f.selection.lineage.project_id
        ),
    ] {
        let (status, body) = read(&app, &path).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let attention = body["data"]["attention"].as_array().unwrap();
        assert!(attention.is_empty(), "{path}: {body}");
        // No review owner is mounted here, so the count stays unknown, never zero.
        assert!(body["data"]["counts"]["needs_you"]["value"].is_null());
    }
    let (status, list) = read(&app, "/api/v1/attention?kind=worker_offline").await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(
        list["data"]["items"].as_array().unwrap().is_empty(),
        "{list}"
    );
    let (status, workers) = read(&app, "/api/workers").await;
    assert_eq!(status, StatusCode::OK, "{workers}");
    for id in [f.node.node_id, idle] {
        let row = (workers.as_array().unwrap().iter())
            .find(|w| w["id"] == json!(id))
            .unwrap_or_else(|| panic!("{id}: {workers}"));
        assert_eq!(row["status"], "offline", "{row}");
    }
}

/// Owner decision 2026-12-09: an uncertain operation is no attention entry;
/// the envelope still names it as pending, for this principal and scope only.
#[tokio::test]
async fn overview_uncertain_operations_are_pending_not_attention() {
    use serde_json::json;
    use uuid::Uuid;
    let f = common::profiled::fixture().await;
    common::profiled::insert(&f).await;
    let pool = f.db.pool().await;
    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO users(id,email,role,issuer,subject,created_at) VALUES($1,'other@localhost','owner','dev','other@localhost',now())").bind(other).execute(&pool).await.unwrap();
    let own = Uuid::new_v4();
    let foreign = Uuid::new_v4();
    let scope = json!({"kind":"project","project_id":f.selection.lineage.project_id});
    let digest = format!("sha256:{}", "a".repeat(64));
    // Synthetic retained journal fixtures, read through the journal owner. These
    // do not claim a dispatched domain action or manufacture domain receipts.
    for (id, principal) in [(own, f.actor), (foreign, other)] {
        let response = json!({"operation_id":id,"disposition":"unknown","request_digest":digest,"scope":scope,"created_at":"1970-01-01T00:16:40.000Z","updated_at":"1970-01-01T00:16:40.000Z","subject_refs":[],"receipt_refs":[],"affected_entities":[],"recovery":"lookup_original"});
        sqlx::query("INSERT INTO dashboard_operations(operation_id,principal_id,kind,scope,request_digest,disposition,response,created_at,updated_at) VALUES($1,$2,'task.create',$3,$4,'unknown',$5,to_timestamp(1000),to_timestamp(1000))").bind(id).bind(principal).bind(&scope).bind(&digest).bind(response).execute(&pool).await.unwrap();
    }
    let app = aq_server::build_admin_router(f.state.clone());
    let (_, body) = read(&app, "/api/v1/overview").await;
    assert!(
        !body["data"]["attention"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["kind"] == "uncertain_operation" || v["subject"]["id"] == json!(own)),
        "{body}"
    );
    assert_eq!(body["pending_operations"], json!([own]));
    assert!(!body.to_string().contains(&foreign.to_string()));
    let (_, excluded) = read(
        &app,
        &format!("/api/v1/overview?scope=project:{}", Uuid::new_v4()),
    )
    .await;
    assert!(!excluded.to_string().contains(&own.to_string()));
}

/// A worker whose machine defers sandbox admission is ineligible with no idle slots at once,
/// and attention once the deferral is older than the node-limits Setting allows.
#[tokio::test]
async fn a_deferring_worker_is_ineligible_then_attention_after_the_setting() {
    use serde_json::json;
    let now = common::profiled::NOW;
    let f = common::profiled::fixture().await;
    let pool = f.db.pool().await;
    let node = f.node.node_id;
    sqlx::query(
        "UPDATE nodes SET last_seen_at=to_timestamp($2::double precision/1000) WHERE id=$1",
    )
    .bind(node)
    .bind(now as i64)
    .execute(&pool)
    .await
    .unwrap();
    let deferral = json!({"code": "sandbox_disk_headroom_unavailable", "since_ms": now - 600_000,
        "available_bytes": 24_905_654_272_u64, "required_bytes": 34_359_738_368_u64});
    let report = json!({"schema_version": 1, "machine": {"kind": "local"}, "observed_at_ms": now,
        "source": "linux", "host_probe": "not_applicable", "logical_cpus": 8,
        "memory_total_bytes": 100, "memory_used_bytes": 10, "cpu_busy_bps": 0,
        "sandbox_admission": deferral});
    sqlx::query("INSERT INTO node_machine_reports(node_id,report,received_at_ms) VALUES($1,$2,$3)")
        .bind(node)
        .bind(report)
        .bind(now as i64)
        .execute(&pool)
        .await
        .unwrap();
    let app = aq_server::build_admin_router(f.state.clone());
    let (status, capacity) = read(&app, "/api/v1/capacity").await;
    assert_eq!(status, StatusCode::OK, "{capacity}");
    let entry = capacity["data"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node"]["id"] == json!(node))
        .cloned()
        .unwrap();
    assert_eq!(entry["eligibility"]["state"], "ineligible");
    assert!(
        entry["eligibility"]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("sandbox_admission_deferred"))
    );
    assert_eq!(entry["slots"]["idle"], 0, "{entry}");
    assert_eq!(
        entry["sandbox_admission"]["code"],
        "sandbox_disk_headroom_unavailable"
    );
    assert_eq!(
        entry["sandbox_admission"]["required_bytes"],
        34_359_738_368_u64
    );
    let attention = |body: &serde_json::Value| {
        let items = body["data"]["attention"].as_array().unwrap();
        items
            .iter()
            .find(|v| v["kind"] == "sandbox_admission_deferred")
            .cloned()
    };
    // Swarm explains an active hold immediately, even before the reminder.
    let (status, swarm) = read(&app, "/api/v1/swarm").await;
    assert_eq!(status, StatusCode::OK, "{swarm}");
    let worker = swarm["data"]["machines"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|machine| machine["nodes"].as_array().unwrap())
        .find(|n| n["node"]["id"] == json!(node))
        .unwrap();
    let hold = worker["holding"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["code"] == "sandbox_admission_deferred")
        .unwrap();
    assert_eq!(
        hold["message"],
        "Low disk space · 23.1 GiB free · 32 GiB required"
    );
    assert_eq!(
        hold["remedy"],
        "Free space on the sandbox disk. AQ resumes automatically."
    );
    // Ten minutes is under the default thirty.
    let (_, overview) = read(&app, "/api/v1/overview").await;
    assert_eq!(attention(&overview), None, "{overview}");
    sqlx::query("UPDATE role_settings SET node_limits='{\"sandbox_headroom_bytes\":1,\"build_cache_keys_kept\":2,\"admission_deferral_attention_ms\":300000}'")
        .execute(&pool)
        .await
        .unwrap();
    let (_, overview) = read(&app, "/api/v1/overview").await;
    let item = attention(&overview).expect("a worker deferred past the Setting is attention");
    assert_eq!(item["subject"]["id"], json!(node));
    assert!(
        item["reason"]
            .as_str()
            .unwrap()
            .contains("Low disk space · 23.1 GiB free · 32 GiB required. Free space on the sandbox disk. AQ resumes automatically."),
        "{item}"
    );
    sqlx::query(
        "UPDATE node_machine_reports SET report=report-'sandbox_admission' WHERE node_id=$1",
    )
    .bind(node)
    .execute(&pool)
    .await
    .unwrap();
    let (_, overview) = read(&app, "/api/v1/overview").await;
    assert_eq!(attention(&overview), None);
    let (_, capacity) = read(&app, "/api/v1/capacity").await;
    assert!(!capacity.to_string().contains("sandbox_admission_deferred"));
    let (status, swarm) = read(&app, "/api/v1/swarm").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!swarm.to_string().contains("sandbox_admission_deferred"));
}
