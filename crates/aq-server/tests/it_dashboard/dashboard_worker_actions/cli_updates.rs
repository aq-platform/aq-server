use super::*;
use std::sync::atomic::Ordering;

async fn update(app: &Router, machine: &str, body: &Value) -> (StatusCode, Value) {
    send(
        app,
        &format!("/api/v1/machines/{machine}/cli-update"),
        body,
        true,
    )
    .await
}
async fn send(app: &Router, path: &str, body: &Value, csrf: bool) -> (StatusCode, Value) {
    let mut req = Request::post(path)
        .header("x-aq-dev-email", "owner@localhost")
        .header("content-type", "application/json");
    if csrf {
        req = req.header("x-aq-request", "1");
    }
    let response = app
        .clone()
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
async fn report(f: &Fixture, version: u32, harnesses: Value) -> Value {
    let app = aq_server::build_worker_router(f.state.clone());
    let response = app
        .oneshot(
            Request::post("/v1/worker/control")
                .header("authorization", format!("Bearer {}", f.credential))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"schema_version":version,"harnesses":harnesses}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}
async fn progress(app: &Router) -> Value {
    let response = app
        .clone()
        .oneshot(
            Request::get("/api/v1/swarm")
                .header("x-aq-dev-email", "owner@localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    body["data"]["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "desktop")
        .unwrap()["cli_fetch_progress"]
        .clone()
}

#[tokio::test]
async fn scoped_update_is_idempotent_authorized_and_audited() {
    let (f, pool, app) = machine(1).await;
    let body = json!({"operation_id":Uuid::new_v4(),"cli":"codex"});
    let path = "/api/v1/machines/desktop/cli-update";
    assert_eq!(
        send(&app, path, &body, false).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(update(&app, "absent", &body).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        update(
            &app,
            "desktop",
            &json!({"operation_id":Uuid::new_v4(),"cli":"unknown"})
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (a, b) = tokio::join!(
        update(&app, "desktop", &body),
        update(&app, "desktop", &body)
    );
    assert_eq!(a.0, StatusCode::OK);
    assert_eq!(a, b);
    assert_eq!(a.1["requested_by"], json!(f.actor));
    assert_eq!(a.1["requested_at_ms"], json!(common::profiled::NOW));
    assert_eq!(update(&app, "desktop", &body).await.1, a.1);
    assert_eq!(update(&app, "other", &body).await.0, StatusCode::CONFLICT);
    let mut changed = body.clone();
    changed["cli"] = json!("claude-code");
    assert_eq!(
        update(&app, "desktop", &changed).await.0,
        StatusCode::CONFLICT
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM machine_cli_updates")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    // An unprivileged retry is denied before receipt lookup.
    sqlx::query("UPDATE users SET role='viewer' WHERE id=$1")
        .bind(f.actor)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        update(&app, "desktop", &body).await.0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn request_reaches_only_its_machine_and_reports_phases_errors_and_completion() {
    let (f, pool, app) = machine(2).await;
    let legacy = report(&f, 1, json!([])).await;
    let slots = report(&f, 2, json!([])).await;
    #[cfg(feature = "provider_records")]
    {
        let spec = aq_provider_records::Spec {
            provider: "google".into(),
            credential_kind: "antigravity_oauth_token".into(),
            account_reference: "owner".into(),
            endpoint_reference: "cloud".into(),
            machines: aq_provider_records::Machines::Only(vec![f.node.node_id]),
            source_file: None,
            local_endpoints: vec![],
        };
        aq_provider_records::store::insert(
            &mut *pool.acquire().await.unwrap(),
            Uuid::new_v4(),
            &spec,
            None,
            1,
        )
        .await
        .unwrap();
    }
    let ordinary = report(&f, 3, json!([])).await;
    assert_eq!(progress(&app).await, json!([]));
    let (_, receipt) = update(
        &app,
        "desktop",
        &json!({"operation_id":Uuid::new_v4(),"cli":"codex"}),
    )
    .await;
    assert_eq!(report(&f, 1, json!([])).await, legacy);
    assert_eq!(report(&f, 2, json!([])).await, slots);
    let desired = report(&f, 3, json!([])).await;
    let pin = desired["harnesses"]["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == "codex")
        .unwrap();
    assert_eq!(pin["name"], "codex");
    assert_eq!(pin["version"], receipt["version"]);
    assert_eq!(pin["bundle_digest"], receipt["bundle_digest"]);
    assert!(desired["harnesses"]["fetch_timeout_ms"].as_u64().unwrap() > 0);
    let p = progress(&app).await;
    assert_eq!(p[0]["state"], "pending");
    assert_eq!(p[0]["phase"], "requested");
    assert!(p[0]["started_at"].is_string());
    assert_eq!(p[0]["fresh"], false);
    // Another service machine's control response remains ordinary.
    let other = common::profiled::fixture_on(
        f.db.clone(),
        Some((
            f.actor,
            aq_selection::TaskLineage {
                project_id: Uuid::new_v4(),
                workspace_id: Uuid::new_v4(),
                task_id: Uuid::new_v4(),
            },
        )),
    )
    .await;
    mc::claim_key(
        &mut *pool.acquire().await.unwrap(),
        other.node.node_id,
        "other",
    )
    .await
    .unwrap();
    let other_reply = report(&other, 3, json!([])).await;
    assert!(
        other_reply["harnesses"]["harnesses"]
            .as_array()
            .is_none_or(|hs| hs.iter().all(|h| h["name"] != "codex"))
    );
    for expected in ordinary["harnesses"]["harnesses"]
        .as_array()
        .into_iter()
        .flatten()
    {
        assert!(
            desired["harnesses"]["harnesses"]
                .as_array()
                .unwrap()
                .contains(expected)
        );
    }
    f.time.fetch_add(1, Ordering::SeqCst);
    let failed = json!([{"name":"codex","version":receipt["version"],"installed":false,"waiting":{"code":"harness_bundle_fetch_failed","cli":"codex","version":receipt["version"],"reason":"download interrupted"}}]);
    report(&f, 3, failed).await;
    let p = progress(&app).await;
    assert_eq!(p[0]["state"], "failed");
    assert_eq!(p[0]["phase"], "waiting");
    assert!(
        p[0]["last_error"]
            .as_str()
            .unwrap()
            .contains("download interrupted")
    );
    assert!(p[0]["updated_at"].as_str().unwrap() > p[0]["started_at"].as_str().unwrap());
    assert_eq!(p[0]["fresh"], true);
    let mut installed = json!([{"name":"codex","version":receipt["version"],"installed":true,"bundle_digest":"0".repeat(64)}]);
    assert_eq!(
        report(&f, 3, installed.clone()).await["harnesses"],
        desired["harnesses"]
    );
    assert_eq!(progress(&app).await[0]["state"], "pending");
    installed[0]["bundle_digest"] = receipt["bundle_digest"].clone();
    assert_eq!(
        report(&f, 3, installed).await["harnesses"],
        ordinary["harnesses"]
    );
    let p = progress(&app).await;
    assert_eq!(p[0]["state"], "installed");
    assert!(p[0]["last_error"].is_null());
    let completed: Option<i64> =
        sqlx::query_scalar("SELECT completed_at_ms FROM machine_cli_updates WHERE operation_id=$1")
            .bind(
                receipt["operation_id"]
                    .as_str()
                    .unwrap()
                    .parse::<Uuid>()
                    .unwrap(),
            )
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(completed.is_some());
    f.time.fetch_add(
        aq_machine_control::limits::current().inventory_freshness_ms as i64 + 1,
        Ordering::SeqCst,
    );
    assert_eq!(progress(&app).await[0]["fresh"], false);
}

#[tokio::test]
async fn unsolicited_reports_have_unknown_start_and_old_reports_do_not_complete_new_requests() {
    let (f, pool, app) = machine(1).await;
    let catalog = aq_harness_catalog::catalog();
    let cli = catalog
        .harnesses
        .iter()
        .find(|h| h.name == "codex")
        .unwrap();
    let installed = json!([{"name":"codex","version":cli.cli_version,"installed":true,"bundle_digest":cli.bundle.archive_sha256}]);
    report(&f, 3, installed).await;
    let p = progress(&app).await;
    assert_eq!(p[0]["state"], "installed");
    assert!(p[0]["started_at"].is_null());
    f.time.fetch_add(1, Ordering::SeqCst);
    let (_, r) = update(
        &app,
        "desktop",
        &json!({"operation_id":Uuid::new_v4(),"cli":"codex"}),
    )
    .await;
    assert_eq!(progress(&app).await[0]["phase"], "requested");
    // Recover the same durable receipt through a rebuilt router.
    let rebuilt = aq_server::build_admin_router(f.state.clone());
    assert_eq!(
        update(
            &rebuilt,
            "desktop",
            &json!({"operation_id":r["operation_id"],"cli":"codex"})
        )
        .await
        .1,
        r
    );
    sqlx::query("UPDATE nodes SET revoked_at=now() WHERE machine_key='desktop'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        update(
            &app,
            "desktop",
            &json!({"operation_id":Uuid::new_v4(),"cli":"codex"})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn completed_latest_request_does_not_restore_superseded_pins() {
    let (f, pool, app) = machine(1).await;
    let ordinary = report(&f, 3, json!([])).await;
    update(
        &app,
        "desktop",
        &json!({"operation_id":Uuid::new_v4(),"cli":"codex"}),
    )
    .await;
    // An earlier catalog pin is still unacknowledged when a newer request succeeds.
    sqlx::query("UPDATE machine_cli_updates SET version='older'")
        .execute(&pool)
        .await
        .unwrap();
    let (_, r) = update(
        &app,
        "desktop",
        &json!({"operation_id":Uuid::new_v4(),"cli":"codex"}),
    )
    .await;
    let installed = json!([{"name":"codex","version":r["version"],"installed":true,"bundle_digest":r["bundle_digest"]}]);
    assert_eq!(
        report(&f, 3, installed).await["harnesses"],
        ordinary["harnesses"]
    );
    assert_eq!(
        report(&f, 3, json!([])).await["harnesses"],
        ordinary["harnesses"]
    );
}

#[test]
fn published_update_schemas_match_the_route_types() {
    use aq_server::machine_cli::{CliUpdateReceipt, CliUpdateRequest};
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../protocol/machine-cli/v1");
    for (name, schema) in [
        ("request", schemars::schema_for!(CliUpdateRequest)),
        ("receipt", schemars::schema_for!(CliUpdateReceipt)),
    ] {
        let published: Value = serde_json::from_slice(
            &std::fs::read(root.join(format!("{name}.schema.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(published, serde_json::to_value(schema).unwrap());
    }
}
