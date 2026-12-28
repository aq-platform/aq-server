//! `worker.capabilities.refresh`: the owner or the global supervisor gets a
//! fresh capability inventory from a live node on its current boot. Running
//! attempts are not stopped, drained or handed off; each refusal is specific;
//! the operation ID replays the audit receipt.
use super::*;
use axum::http::StatusCode;

const REFRESH: &str = "/api/v1/commands/worker.capabilities.refresh";
const SHOW: &str = "/api/v1/commands/worker.capabilities.refresh.show";

async fn owner(c: &Case, path: &str, params: Value) -> (StatusCode, Value) {
    let app = aq_server::build_admin_router(c.c.env.env.state.clone());
    common::selection::call(
        &app,
        path,
        Some(json!({"params": params})),
        "owner@localhost",
    )
    .await
}
fn node(c: &Case) -> Uuid {
    c.request.identity.node_id
}
/// The node's last heartbeat is now on the server's clock: it is online.
async fn heartbeat(c: &Case) {
    let now = (c.c.env.env.state.clock)();
    sqlx::query("UPDATE nodes SET last_seen_at=$2 WHERE id=$1")
        .bind(node(c))
        .bind(now)
        .execute(&c.c.env.env.pool)
        .await
        .unwrap();
}
async fn revision(c: &Case) -> i64 {
    sqlx::query_scalar("SELECT revision FROM intelligence_node_snapshots WHERE node_id=$1")
        .bind(node(c))
        .fetch_one(&c.c.env.env.pool)
        .await
        .unwrap()
}
/// What a stop, drain or handoff would change on the node: its attempts, its
/// machine control and its handoff requests.
async fn attempts_and_controls(c: &Case) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
           'attempts',(SELECT COALESCE(jsonb_agg(jsonb_build_array(attempt_id,holds_task,state) ORDER BY attempt_id),'[]') FROM execution_attempts WHERE node_id=$1),
           'node',(SELECT to_jsonb(n)-'last_seen_at' FROM nodes n WHERE id=$1))",
    )
    .bind(node(c))
    .fetch_one(&c.c.env.env.pool)
    .await
    .unwrap()
}
async fn receipt_row(c: &Case, operation: Uuid) -> (String, Option<String>, String) {
    sqlx::query_as(
        "SELECT outcome,reason_code,caller_kind FROM worker_capability_refreshes WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&c.c.env.env.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn refresh_reports_a_newer_inventory_on_the_current_boot_and_leaves_attempts_running() {
    let mut c = setup().await;
    let (status, _, body) = post_inventory(&c, &c.request).await;
    assert_eq!(status, 200, "{body}");
    c.c.request.inventory_sequence = c.request.sequence;
    // A running attempt on the node: the refresh must leave it alone.
    wait_for_offer(&c).await;
    heartbeat(&c).await;
    let before = attempts_and_controls(&c).await;
    assert_eq!(before["attempts"].as_array().unwrap().len(), 1, "{before}");
    let first = revision(&c).await;
    let digest = "b".repeat(64);
    let harness = &c.c.env.input.node.harnesses[0];
    let registration = json!({"backend":{"templates":[{"digest":digest,"harnesses":[
        {"harness":harness.harness,"version":harness.cli_version},
        {"harness":"not-installed","version":"1"}
    ]}]}});
    sqlx::query("INSERT INTO delegated_node_boots(node_id,boot_id,registration) VALUES($1,$2,$3) ON CONFLICT(node_id) DO UPDATE SET boot_id=excluded.boot_id,registration=excluded.registration")
        .bind(node(&c)).bind(c.request.identity.boot_id).bind(registration)
        .execute(&c.c.env.env.pool).await.unwrap();
    let operation = Uuid::new_v4();
    let params = json!({"operation_id": operation, "node_id": node(&c),
        "boot_id": c.request.identity.boot_id, "reason": "environment list is stale"});
    // The worker keeps reporting on its own schedule while the command waits.
    let refreshed = owner(&c, REFRESH, params.clone());
    let worker = async {
        let mut next = c.request.clone();
        for _ in 0..200 {
            next = next_inventory(&next);
            let (status, _, body) = post_inventory(&c, &next).await;
            assert_eq!(status, 200, "{body}");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    let (status, body) = tokio::select! {
        r = refreshed => r,
        () = worker => panic!("the refresh never answered"),
    };
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcome"], "refreshed", "{body}");
    assert!(body["reason_code"].is_null(), "{body}");
    assert_eq!(body["boot_id"], json!(c.request.identity.boot_id));
    let previous = body["previous_inventory_revision"].as_i64().unwrap();
    let newer = body["inventory_revision"].as_i64().unwrap();
    assert!(previous >= first && newer > previous, "{body}");
    assert!(revision(&c).await >= newer);
    assert_eq!(body["caller_kind"], "owner");
    let inventory = &body["sandbox_template_inventory"];
    assert_eq!(inventory["boot_id"], body["boot_id"]);
    assert_eq!(inventory["inventory_revision"], newer);
    assert!(inventory["reported_at_ms"].as_u64().is_some());
    let templates = inventory["templates"].as_array().unwrap();
    assert_eq!(templates.len(), 2);
    assert_eq!(templates[0]["template_digest"], digest);
    assert_eq!(templates[0]["harness"], harness.harness);
    assert_eq!(templates[0]["cli_version"], harness.cli_version);
    assert_eq!(templates[0]["adapter_id"], harness.adapter.id.as_str());
    assert_eq!(
        templates[0]["adapter_digest"],
        harness.adapter.digest.as_str()
    );
    assert_eq!(templates[1]["adapter_id"], "unreported");
    for template in templates {
        assert_eq!(template["boot_id"], body["boot_id"]);
        assert_eq!(template["reported_at_ms"], inventory["reported_at_ms"]);
    }
    // Later reports do not mutate the body retained by replay/show.
    sqlx::query("UPDATE intelligence_node_snapshots SET snapshot=jsonb_set(snapshot,'{observed_at_ms}','0') WHERE node_id=$1")
        .bind(node(&c)).execute(&c.c.env.env.pool).await.unwrap();

    // No attempt was stopped, drained or handed off, and the node is unchanged.
    assert_eq!(attempts_and_controls(&c).await, before);
    // The same operation replays the receipt; other content is a conflict.
    let (status, replay) = owner(&c, REFRESH, params.clone()).await;
    assert_eq!((status, &replay), (StatusCode::OK, &body));
    let mut changed = params.clone();
    changed["reason"] = json!("another reason");
    let (status, conflict) = owner(&c, REFRESH, changed).await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    // The audit receipt is recorded and readable.
    assert_eq!(
        receipt_row(&c, operation).await,
        ("refreshed".into(), None, "owner".into())
    );
    let (status, shown) = owner(&c, SHOW, json!({"operation_id": operation})).await;
    assert_eq!((status, &shown), (StatusCode::OK, &body));
    assert_eq!(shown["reason"], "environment list is stale");
    let (status, _) = owner(&c, SHOW, json!({"operation_id": Uuid::new_v4()})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn offline_node_other_boot_full_quota_and_no_new_inventory_are_distinct_refusals() {
    let c = setup().await;
    record(&c, &c.request).await;
    let pool = &c.c.env.env.pool;
    let refuse = |params: Value| {
        let c = &c;
        async move {
            let operation = Uuid::new_v4();
            let mut params = params;
            params["operation_id"] = json!(operation);
            params["reason"] = json!("fixture");
            let (status, body) = owner(c, REFRESH, params).await;
            assert_eq!(body["outcome"], "refused", "{body}");
            let row = receipt_row(c, operation).await;
            assert_eq!(row.1.as_deref(), body["reason_code"].as_str());
            (status, body)
        }
    };
    let here = json!({"node_id": node(&c), "wait_ms": 0});
    // Offline: no heartbeat within offline_after.
    sqlx::query("UPDATE nodes SET last_seen_at=NULL WHERE id=$1")
        .bind(node(&c))
        .execute(pool)
        .await
        .unwrap();
    let (status, body) = refuse(here.clone()).await;
    assert_eq!(
        (status, body["reason_code"].as_str()),
        (StatusCode::CONFLICT, Some("node_offline")),
        "{body}"
    );
    heartbeat(&c).await;
    // Another boot than the node's current one.
    let mut other = here.clone();
    other["boot_id"] = json!(Uuid::new_v4());
    let (status, body) = refuse(other).await;
    assert_eq!(
        (status, body["reason_code"].as_str()),
        (StatusCode::CONFLICT, Some("boot_mismatch")),
        "{body}"
    );
    assert_eq!(body["current_boot_id"], json!(c.request.identity.boot_id));
    // The node's observation quota is exhausted.
    sqlx::query("INSERT INTO observation_nodes(node_id,event_count) VALUES($1,65536) ON CONFLICT(node_id) DO UPDATE SET event_count=65536")
        .bind(node(&c))
        .execute(pool)
        .await
        .unwrap();
    let (status, body) = refuse(here.clone()).await;
    assert_eq!(
        (status, body["reason_code"].as_str()),
        (StatusCode::CONFLICT, Some("observation_quota_full")),
        "{body}"
    );
    assert_eq!(body["observation_quota"]["resource"], "events", "{body}");
    sqlx::query("UPDATE observation_nodes SET event_count=0 WHERE node_id=$1")
        .bind(node(&c))
        .execute(pool)
        .await
        .unwrap();
    // A live node that commits nothing new within the bound.
    let (status, body) = refuse(here.clone()).await;
    assert_eq!(
        (status, body["reason_code"].as_str()),
        (StatusCode::CONFLICT, Some("no_new_inventory")),
        "{body}"
    );
    assert_eq!(body["previous_inventory_revision"], revision(&c).await);
    // An unknown node.
    let (status, body) = refuse(json!({"node_id": Uuid::new_v4()})).await;
    assert_eq!(
        (status, body["reason_code"].as_str()),
        (StatusCode::NOT_FOUND, Some("node_not_found")),
        "{body}"
    );
    // Invalid requests record nothing.
    let (status, _) = owner(
        &c,
        REFRESH,
        json!({"operation_id": Uuid::new_v4(), "node_id": node(&c), "reason": " "}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// The global supervisor reaches the command through the owner bridge; a
/// project supervisor and a task agent are refused with the reason.
#[tokio::test]
async fn global_supervisor_may_refresh_and_a_project_supervisor_may_not() {
    let c = setup().await;
    record(&c, &c.request).await;
    heartbeat(&c).await;
    let (state, pool) = (&c.c.env.env.state, &c.c.env.env.pool);
    let machine = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state.clone()),
    );
    let params = |operation: Uuid| json!({"operation_id": operation, "node_id": node(&c), "reason": "fixture", "wait_ms": 0});
    let project = c.c.env.frozen.project.binding.project_id;
    let local = common::supervisor::supervisor_token(state, pool, Some(project)).await;
    let (status, body) = common::supervisor::supervised(
        &machine,
        &local,
        "worker.capabilities.refresh",
        params(Uuid::new_v4()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.to_string()
            .contains("Only the owner or the global supervisor can refresh"),
        "{body}"
    );
    let global = common::supervisor::supervisor_token(state, pool, None).await;
    let operation = Uuid::new_v4();
    let (status, body) = common::supervisor::supervised(
        &machine,
        &global,
        "worker.capabilities.refresh",
        params(operation),
    )
    .await;
    // The node commits nothing within wait_ms 0: a recorded refusal by the supervisor.
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason_code"], "no_new_inventory", "{body}");
    assert_eq!(
        receipt_row(&c, operation).await,
        (
            "refused".into(),
            Some("no_new_inventory".into()),
            "global_supervisor".into()
        )
    );
}

#[tokio::test]
async fn refresh_with_no_templates_still_saves_a_boot_bound_inventory_body() {
    let c = setup().await;
    record(&c, &c.request).await;
    heartbeat(&c).await;
    sqlx::query("INSERT INTO delegated_node_boots(node_id,boot_id,registration) VALUES($1,$2,$3) ON CONFLICT(node_id) DO UPDATE SET boot_id=excluded.boot_id,registration=excluded.registration")
        .bind(node(&c)).bind(c.request.identity.boot_id)
        .bind(json!({"backend":{"templates":[]}}))
        .execute(&c.c.env.env.pool).await.unwrap();
    let operation = Uuid::new_v4();
    let refresh = owner(
        &c,
        REFRESH,
        json!({
            "operation_id": operation, "node_id": node(&c), "reason": "check empty inventory"
        }),
    );
    let worker = async {
        let mut next = c.request.clone();
        loop {
            next = next_inventory(&next);
            record(&c, &next).await;
            tokio::task::yield_now().await;
        }
    };
    let (status, body) = tokio::select! {
        r = refresh => r,
        () = worker => unreachable!(),
    };
    assert_eq!(status, StatusCode::OK, "{body}");
    let inventory = &body["sandbox_template_inventory"];
    assert_eq!(inventory["boot_id"], c.request.identity.boot_id.to_string());
    assert_eq!(inventory["inventory_revision"], body["inventory_revision"]);
    assert!(inventory["reported_at_ms"].as_u64().is_some());
    assert_eq!(inventory["templates_reported"], true);
    assert_eq!(inventory["templates"], json!([]));
    let (status, shown) = owner(&c, SHOW, json!({"operation_id":operation})).await;
    assert_eq!((status, shown), (StatusCode::OK, body));
}
