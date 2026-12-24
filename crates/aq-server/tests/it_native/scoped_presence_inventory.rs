//! Qualified synthetic definitions, actual private reads/current auth/SQL owners.
use crate::common;
use aq_admission::{Digest, scoped_presence::*};
use aq_server::{
    profiled_execution::{policies, presence::inventory},
    worker_api,
};
use common::presence as presence_fixture;
use presence_fixture::{Case, definition, setup};
use serde_json::{Value, json};
use uuid::Uuid;

mod capability_refresh;

#[test]
fn exhausted_database_pool_is_retryable_not_internal() {
    use axum::response::IntoResponse;
    let response = aq_server::error::db(sqlx::Error::PoolTimedOut).into_response();
    assert_eq!(response.status(), 503);
    assert_eq!(response.headers()["retry-after"], "1");
}

async fn auth(c: &Case) -> worker_api::AuthenticatedNode {
    let mut h = axum::http::HeaderMap::new();
    h.insert(
        "authorization",
        format!("Bearer {}", c.c.env.env.credential)
            .parse()
            .unwrap(),
    );
    worker_api::authenticate_context(&c.c.env.env.state, &h)
        .await
        .unwrap()
}
/// Records `r`, repeating while the server answers a retryable 503 (an exact
/// retry replays; a refused attempt recorded nothing).
async fn record(c: &Case, r: &InventoryV2) -> InventoryReceipt {
    let node = auth(c).await;
    common::retry::while_retryable(common::retry::busy, || {
        inventory::record(&c.c.env.env.state, &node, r)
    })
    .await
    .unwrap_or_else(|error| panic!("inventory seq{} failed: {error:?}", r.sequence))
}
async fn epoch(c: &Case) -> (i64, String, i64) {
    sqlx::query_as("SELECT compatibility_epoch,mode,revision FROM profiled_inventory_semantic_heads WHERE node_id=$1").bind(c.request.identity.node_id).fetch_one(&c.c.env.env.pool).await.unwrap()
}
#[tokio::test]
async fn actual_qualified_private_owner_records_provisionability_and_exact_replay_never_retimes() {
    let c = setup().await;
    let old_shape = serde_json::to_vec(&c.request).unwrap();
    let old_value: Value = serde_json::from_slice(&old_shape).unwrap();
    assert!(old_value.get("template_harness_qualifications").is_none());
    assert!(old_value.get("ollama_models").is_none());
    let old_request = decode_inventory(&old_shape).unwrap();
    let first = record(&c, &old_request).await;
    first.validate_for(&c.request).unwrap();
    assert_eq!(epoch(&c).await, (1, "scoped_v1".into(), 1));
    let snapshot: Value =
        sqlx::query_scalar("SELECT snapshot FROM intelligence_node_snapshots WHERE node_id=$1")
            .bind(c.request.identity.node_id)
            .fetch_one(&c.c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(snapshot["credential_bindings"][0]["available"], false);
    assert!(!snapshot["credential_bindings"][0]["preparation"].is_null());
    assert_eq!(
        aq_selection::digest(&snapshot).unwrap(),
        first.inventory.snapshot_digest
    );
    let replay = record(&c, &c.request).await;
    assert_eq!(
        serde_json::to_value(&first).unwrap(),
        serde_json::to_value(&replay).unwrap()
    );
    assert_eq!(epoch(&c).await, (1, "scoped_v1".into(), 1));
    let mut changed = c.request.clone();
    changed.ttl_ms -= 1;
    assert!(
        inventory::record(&c.c.env.env.state, &auth(&c).await, &changed)
            .await
            .is_err()
    );
}
#[tokio::test]
async fn compatible_revisions_preserve_epoch_but_new_legacy_and_restore_create_barriers() {
    let c = setup().await;
    record(&c, &c.request).await;
    let mut next = next_inventory(&c.request);
    record(&c, &next).await;
    assert_eq!(epoch(&c).await, (1, "scoped_v1".into(), 2));
    let legacy = json!({"operation_id":Uuid::new_v4(),"boot_id":c.request.identity.boot_id,"sequence":4,"ttl_ms":30_000,"qualifications":c.request.qualifications,"credentials":[]});
    let response = common::native_offer::post(
        &c.c.env.env.state,
        &c.c.env.env.credential,
        "/v1/worker/intelligence/inventory",
        serde_json::to_vec(&legacy).unwrap(),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(epoch(&c).await, (2, "legacy".into(), 3));
    next.operation_id = Uuid::new_v4();
    next.sequence = 5;
    record(&c, &next).await;
    assert_eq!(epoch(&c).await, (3, "scoped_v1".into(), 4));
    // Historical v1 retry must not reinstall its snapshot or invalidate v2 again.
    let response = common::native_offer::post(
        &c.c.env.env.state,
        &c.c.env.env.credential,
        "/v1/worker/intelligence/inventory",
        serde_json::to_vec(&legacy).unwrap(),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(epoch(&c).await, (3, "scoped_v1".into(), 4));
}
#[tokio::test]
async fn missing_exact_qualification_or_referenced_body_is_not_capability_inference() {
    let c = setup().await;
    let mut config = (*c.c.env.env.state.config).clone();
    let mut profiled = (**config.profiled_execution.as_ref().unwrap()).clone();
    profiled
        .definition_bodies
        .retain(|d| d.artifact().id.as_str() != "aq.presence-adapter/test");
    profiled.revision += 1;
    config.profiled_execution = Some(std::sync::Arc::new(profiled));
    let mut state = c.c.env.env.state.clone();
    state.config = std::sync::Arc::new(config);
    policies::install(&state).await.unwrap();
    assert!(
        inventory::record(&state, &auth(&c).await, &c.request)
            .await
            .is_err()
    );
    assert!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM profiled_presence_operations")
            .fetch_one(&c.c.env.env.pool)
            .await
            .unwrap()
            == 0
    );
}
#[tokio::test]
async fn empty_inventory_derives_only_actual_authorized_backing_and_never_installed() {
    let c = setup().await;
    let mut request = c.request.clone();
    request.provisionable_only.clear();
    let ack = record(&c, &request).await;
    let snapshot: Value =
        sqlx::query_scalar("SELECT snapshot FROM intelligence_node_snapshots WHERE node_id=$1")
            .bind(request.identity.node_id)
            .fetch_one(&c.c.env.env.pool)
            .await
            .unwrap();
    let bindings = snapshot["credential_bindings"].as_array().unwrap();
    assert!(!bindings.is_empty());
    assert!(
        bindings
            .iter()
            .all(|b| b["available"] == false && !b["preparation"].is_null())
    );
    assert_eq!(
        aq_selection::digest(&snapshot).unwrap(),
        ack.inventory.snapshot_digest
    );
    let mut next = request;
    next.operation_id = Uuid::new_v4();
    next.sequence += 1;
    next.provisionable_only.push(CredentialReference {
        profile: common::profiled::artifact("unknown-credential", b"not backed"),
        revision: 1,
    });
    assert!(
        inventory::record(&c.c.env.env.state, &auth(&c).await, &next)
            .await
            .is_err()
    );
    assert_eq!(epoch(&c).await, (1, "scoped_v1".into(), 1));
}
#[tokio::test]
async fn only_qualified_docker_runtime_offers_docker_only_credentials() {
    let mut c = setup().await;
    let mut config = (*c.c.env.env.state.config).clone();
    let mut registry = config.intelligence.as_ref().unwrap().config.clone();
    registry.revision += 1;
    registry.credentials[0].allowed_backends = vec![aq_selection::BackendKind::DockerLocal];
    config.intelligence = Some(std::sync::Arc::new(registry.load().unwrap()));
    // Simulate a restarted daemon with this startup registry. Cloning Config
    // alone keeps the previous daemon's live provider snapshot.
    #[cfg(feature = "provider_records")]
    {
        config.provider_records = Default::default();
    }
    c.c.env.env.state.config = std::sync::Arc::new(config);
    let app = aq_server::build_admin_router(c.c.env.env.state.clone());
    assert_eq!(
        common::selection::call(
            &app,
            "/api/intelligence/register",
            Some(json!({})),
            "owner@localhost",
        )
        .await
        .0,
        200
    );
    c.request.provisionable_only.clear();

    for (sequence, backend, expected) in [
        (2, None, 0),
        (3, Some(aq_selection::BackendKind::Boat), 0),
        (4, Some(aq_selection::BackendKind::DockerLocal), 1),
    ] {
        let mut config = (*c.c.env.env.state.config).clone();
        let mut profile = (**config.profiled_execution.as_ref().unwrap()).clone();
        profile.qualified_runtimes[0].backend_kind = backend;
        profile.revision += 1;
        config.profiled_execution = Some(std::sync::Arc::new(profile));
        c.c.env.env.state.config = std::sync::Arc::new(config);
        policies::install(&c.c.env.env.state).await.unwrap();
        c.request.sequence = sequence;
        c.request.operation_id = Uuid::new_v4();
        record(&c, &c.request).await;

        let snapshot: aq_selection::CapabilitySnapshot =
            sqlx::query_scalar::<_, sqlx::types::Json<aq_selection::CapabilitySnapshot>>(
                "SELECT snapshot FROM intelligence_node_snapshots WHERE node_id=$1",
            )
            .bind(c.request.identity.node_id)
            .fetch_one(&c.c.env.env.pool)
            .await
            .unwrap()
            .0;
        assert_eq!(snapshot.backend_kind, backend);
        let restricted_profile = &c.c.env.input.credentials[0].profile;
        let restricted = snapshot
            .credential_bindings
            .iter()
            .filter(|b| &b.credential_profile == restricted_profile)
            .count();
        assert_eq!(restricted, expected);
    }
}

#[tokio::test]
async fn qualification_change_then_restore_retains_barrier_and_exact_retry_cannot_reset_it() {
    let c = setup().await;
    record(&c, &c.request).await;
    let mut config = (*c.c.env.env.state.config).clone();
    let mut profiled = (**config.profiled_execution.as_ref().unwrap()).clone();
    let old = profiled
        .definition_bodies
        .iter()
        .find(|d| d.artifact() == &c.request.negotiation.qualification)
        .unwrap();
    let mut q: Qualification = serde_json::from_str(old.body()).unwrap();
    q.maximum_age_ms = 29_999;
    q.maximum_ttl_ms = 29_999;
    let new = definition(
        "aq.scoped-material-presence-qualification/test-second",
        serde_json::to_string(&q).unwrap(),
    );
    let reference = new.artifact().clone();
    profiled.definition_bodies.push(new);
    profiled.revision += 1;
    config.profiled_execution = Some(std::sync::Arc::new(profiled));
    let mut state = c.c.env.env.state.clone();
    state.config = std::sync::Arc::new(config);
    policies::install(&state).await.unwrap();
    let mut next = c.request.clone();
    next.operation_id = Uuid::new_v4();
    next.sequence = 3;
    next.ttl_ms = 29_999;
    next.negotiation.qualification = reference;
    inventory::record(&state, &auth(&c).await, &next)
        .await
        .unwrap();
    assert_eq!(epoch(&c).await, (2, "scoped_v1".into(), 2));
    let mut restored = c.request.clone();
    restored.operation_id = Uuid::new_v4();
    restored.sequence = 4;
    inventory::record(&state, &auth(&c).await, &restored)
        .await
        .unwrap();
    assert_eq!(epoch(&c).await, (3, "scoped_v1".into(), 3));
    inventory::record(&state, &auth(&c).await, &next)
        .await
        .unwrap();
    assert_eq!(epoch(&c).await, (3, "scoped_v1".into(), 3));
}
#[tokio::test]
async fn immutable_operation_bytes_and_derived_head_revisions_cannot_be_retimed_by_sql() {
    let c = setup().await;
    let first = record(&c, &c.request).await;
    assert!(
        sqlx::query(
            "UPDATE profiled_presence_operations SET expires_at_ms=expires_at_ms+1 WHERE node_id=$1"
        )
        .bind(c.request.identity.node_id)
        .execute(&c.c.env.env.pool)
        .await
        .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM profiled_presence_operations WHERE node_id=$1")
            .bind(c.request.identity.node_id)
            .execute(&c.c.env.env.pool)
            .await
            .is_err()
    );
    sqlx::query("UPDATE profiled_inventory_semantic_heads SET revision=999,compatibility_epoch=999 WHERE node_id=$1").bind(c.request.identity.node_id).execute(&c.c.env.env.pool).await.unwrap();
    assert_eq!(epoch(&c).await, (1, "scoped_v1".into(), 1));
    assert!(
        sqlx::query(
            "UPDATE profiled_inventory_semantic_heads SET snapshot_digest=$2 WHERE node_id=$1"
        )
        .bind(c.request.identity.node_id)
        .bind(Digest::of(b"different bytes").as_str())
        .execute(&c.c.env.env.pool)
        .await
        .is_err()
    );
    let (count, logical): (i64, i64) = sqlx::query_as(
        "SELECT operations,logical_bytes FROM profiled_presence_storage WHERE singleton",
    )
    .fetch_one(&c.c.env.env.pool)
    .await
    .unwrap();
    let expected:i64=sqlx::query_scalar("SELECT sum(octet_length(request_bytes)+octet_length(receipt_bytes)+1024)::bigint FROM profiled_presence_operations").fetch_one(&c.c.env.env.pool).await.unwrap();
    assert_eq!(count, 1);
    assert_eq!(logical, expected);
    assert_eq!(
        record(&c, &c.request).await.inventory.snapshot_digest,
        first.inventory.snapshot_digest
    );
}
/// Architecture 0006: the heartbeat log is a rolling record. Row retention
/// keeps a node's newest operations and deletes older ones in bounded
/// batches; the operation the head names and unexpired receipts stay. A
/// repeat of a deleted operation id is refused, never applied a second time.
#[tokio::test]
async fn the_heartbeat_log_keeps_the_newest_operations_and_a_deleted_one_is_not_applied_twice() {
    use aq_server::row_retention::{HeartbeatLog, presence_operations};
    let c = setup().await;
    let pool = &c.c.env.env.pool;
    let node = c.request.identity.node_id;
    record(&c, &c.request).await;
    let mut last = c.request.clone();
    for _ in 0..4 {
        last = next_inventory(&last);
        record(&c, &last).await;
    }
    let sequences = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT sequence FROM profiled_presence_operations WHERE node_id=$1 ORDER BY 1",
        )
        .bind(node)
        .fetch_all(pool)
        .await
        .unwrap()
    };
    let first = c.request.sequence as i64;
    assert_eq!(sequences().await, (first..first + 5).collect::<Vec<_>>());
    let expired: i64 =
        sqlx::query_scalar("SELECT max(expires_at_ms)+1 FROM profiled_presence_operations")
            .fetch_one(pool)
            .await
            .unwrap();
    let log = |keep, delete_batch| HeartbeatLog { keep, delete_batch };
    // A receipt that has not expired is kept, however many are newer.
    assert_eq!(presence_operations(pool, 1, &log(1, 9)).await.unwrap(), 0);
    // While the node has an attempt that is not settled, the inventories of
    // its current boot are kept: a live phase execution reads the one it was
    // selected against by revision and digest.
    let live: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE node_id=$1")
        .bind(node)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(live, 0, "the fixture node starts without attempts");
    let attempt = Uuid::new_v4();
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,true,'{\"status\":\"granted\"}')")
        .bind(attempt).bind(Uuid::new_v4()).bind(node).bind(Uuid::new_v4()).bind(Uuid::new_v4())
        .execute(pool).await.unwrap();
    assert_eq!(
        presence_operations(pool, expired, &log(1, 9))
            .await
            .unwrap(),
        0
    );
    sqlx::query("UPDATE execution_attempts SET holds_task=false,state='{\"status\":\"finished\"}' WHERE attempt_id=$1")
        .bind(attempt).execute(pool).await.unwrap();
    // Bounded batches, oldest first, down to the newest two.
    assert_eq!(
        presence_operations(pool, expired, &log(2, 2))
            .await
            .unwrap(),
        2
    );
    assert_eq!(sequences().await, [first + 2, first + 3, first + 4]);
    assert_eq!(
        presence_operations(pool, expired, &log(2, 2))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        presence_operations(pool, expired, &log(2, 2))
            .await
            .unwrap(),
        0
    );
    assert_eq!(sequences().await, [first + 3, first + 4]);
    // The rows stay immutable: no UPDATE even for row retention, and no
    // ordinary DELETE.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL aq.row_retention='on'")
        .execute(&mut *tx)
        .await
        .unwrap();
    let update = "UPDATE profiled_presence_operations SET sequence=sequence+100 WHERE node_id=$1";
    assert!(
        sqlx::query(update)
            .bind(node)
            .execute(&mut *tx)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
    let delete = "DELETE FROM profiled_presence_operations WHERE node_id=$1";
    assert!(sqlx::query(delete).bind(node).execute(pool).await.is_err());
    // The deleted first heartbeat again: refused, nothing written, head unchanged.
    let head = epoch(&c).await;
    let state = &c.c.env.env.state;
    assert!(
        inventory::record(state, &auth(&c).await, &c.request)
            .await
            .is_err()
    );
    assert_eq!(sequences().await, [first + 3, first + 4]);
    assert_eq!(epoch(&c).await, head);
    // The operation the head names is never deleted, even with keep 1 of
    // newer rows: here it is the newest, so exactly it remains.
    assert_eq!(
        presence_operations(pool, expired, &log(1, 9))
            .await
            .unwrap(),
        1
    );
    assert_eq!(sequences().await, [first + 4]);
    // The current heartbeat still replays its receipt.
    record(&c, &last).await;
}
/// Live acceptance D11: inventory-v2 answered an unlogged 500 while a
/// concurrent owner (a renewal reads the snapshot row FOR SHARE) held the
/// node's snapshot row. A lock timeout is a retryable 503, never a 500.
/// The database's own lock-timeout error (55P03) is raised by a trigger on the
/// snapshot write, so nothing waits and the outcome never depends on timing;
/// a statement timeout (57014) and an exhausted pool are retryable the same way.
#[tokio::test]
async fn snapshot_row_lock_timeout_is_retryable_not_internal() {
    let c = setup().await;
    record(&c, &c.request).await;
    let pool = &c.c.env.env.pool;
    let mut latest = c.request.clone();
    for (code, name) in [("55P03", "lock_not_available"), ("57014", "query_canceled")] {
        let sql = format!(
            "CREATE FUNCTION fixture_snapshot_refuses() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION '{name}' USING ERRCODE='{code}'; END $$; CREATE TRIGGER zz_fixture_snapshot_refuses BEFORE INSERT OR UPDATE ON intelligence_node_snapshots FOR EACH ROW EXECUTE FUNCTION fixture_snapshot_refuses();"
        );
        sqlx::raw_sql(&sql).execute(pool).await.unwrap();
        let next = next_inventory(&latest);
        let error = inventory::record(&c.c.env.env.state, &auth(&c).await, &next)
            .await
            .unwrap_err();
        assert_eq!(error.status(), 503, "{code}: {error:?}");
        assert_eq!(
            error.to_api_error().error,
            "overloaded",
            "{code}: {error:?}"
        );
        sqlx::raw_sql(
            "DROP TRIGGER zz_fixture_snapshot_refuses ON intelligence_node_snapshots; DROP FUNCTION fixture_snapshot_refuses();",
        )
        .execute(pool)
        .await
        .unwrap();
        record(&c, &next).await;
        latest = next;
    }
}

/// Posts `r` to the worker's inventory-v2 route: (status, Retry-After, body).
async fn post_inventory(c: &Case, r: &InventoryV2) -> (u16, Option<String>, Value) {
    let env = &c.c.env.env;
    let path = "/v1/worker/profiled/inventory-v2";
    let bytes = serde_json::to_vec(r).unwrap();
    let response = common::native_offer::post(&env.state, &env.credential, path, bytes).await;
    let status = response.status().as_u16();
    let after = response.headers().get("retry-after");
    let after = after.map(|v| v.to_str().unwrap().to_owned());
    let body = axum::body::to_bytes(response.into_body(), 65_536).await;
    (
        status,
        after,
        serde_json::from_slice(&body.unwrap()).unwrap_or(Value::Null),
    )
}
fn next_inventory(r: &InventoryV2) -> InventoryV2 {
    let mut next = r.clone();
    next.operation_id = Uuid::new_v4();
    next.sequence += 1;
    next
}
/// Holds `sql` (a row lock on `id`) in an open transaction until it is dropped.
async fn hold(c: &Case, sql: &str, id: Uuid) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = c.c.env.env.pool.begin().await.unwrap();
    sqlx::query(sql).bind(id).execute(&mut *tx).await.unwrap();
    tx
}
const NODE_LOCK: &str = "SELECT 1 FROM nodes WHERE id=$1 FOR UPDATE";

/// M1/M6: a lock timeout on a worker endpoint is a retryable 503 with
/// `Retry-After`, never a 500. While a revocation's drain holds the node row
/// FOR UPDATE, inventory-v2's credential check times out (55P03,
/// `reserved_lock_timeout_ms`); once it is released the same request records.
#[tokio::test]
async fn inventory_v2_node_lock_timeout_is_a_retryable_503() {
    let c = setup().await;
    let node = c.request.identity.node_id;
    let held = hold(&c, NODE_LOCK, node).await;
    let (status, after, body) = post_inventory(&c, &c.request).await;
    assert_eq!((status, after.as_deref()), (503, Some("1")), "{body}");
    assert_eq!(body["error"], "overloaded", "{body}");
    drop(held);
    let (status, after, body) = post_inventory(&c, &c.request).await;
    assert_eq!((status, after), (200, None), "{body}");
    serde_json::from_value::<InventoryReceipt>(body)
        .unwrap()
        .validate_for(&c.request)
        .unwrap();
}

async fn wait_for_offer(c: &Case) {
    let mut last_body = Value::Null;
    let offered = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let (status, body) = common::native_offer::poll(&c.c).await;
            assert_eq!(status, 200, "{body}");
            last_body = body;
            let aq_admission::control::ControlReply::Poll(page) =
                aq_admission::control::decode_reply(&serde_json::to_vec(&last_body).unwrap())
                    .unwrap()
            else {
                panic!("{last_body}")
            };
            if !page.offers.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        offered.is_ok(),
        "initial poll did not publish the fixture attempt: {last_body}"
    );
}

/// M1 (swarm phase 1 acceptance): with the dashboard open, an idle slot's
/// inventory-v2 failed with a 500 about every 11 s. The Swarm read locked each
/// holding attempt's node row (`FOR UPDATE`, through the authority loader) and
/// kept it while it waited on the attempt row, so inventory-v2's node lock
/// timed out. Here a worker write holds the attempt row while the read loops.
/// Since the loader's node check became FOR KEY SHARE (0185) even a locking
/// reader no longer fails the write; the Swarm read takes no row lock, so
/// every write records and every read answers.
#[tokio::test]
async fn swarm_reads_never_block_inventory_v2_on_the_node_row() {
    let mut c = setup().await;
    let (status, _, body) = post_inventory(&c, &c.request).await;
    assert_eq!(status, 200, "{body}");
    c.c.request.inventory_sequence = c.request.sequence;
    // Poll may return an empty page after 750 ms while its assembly continues
    // in the background. Wait for the actual offer before testing row locks.
    wait_for_offer(&c).await;
    let (state, pool) = (c.c.env.env.state.clone(), c.c.env.env.pool.clone());
    let node = c.request.identity.node_id;
    let attempt: Uuid = sqlx::query_scalar(
        "SELECT attempt_id FROM execution_attempts WHERE node_id=$1 AND holds_task",
    )
    .bind(node)
    .fetch_one(&pool)
    .await
    .unwrap();
    let app = aq_server::build_admin_router(state.clone());
    let (status, body) =
        common::selection::call(&app, "/api/v1/swarm", None, "owner@localhost").await;
    assert_eq!(status, 200, "{body}");
    let held = hold(
        &c,
        "SELECT 1 FROM execution_attempts WHERE attempt_id=$1 FOR UPDATE",
        attempt,
    )
    .await;

    // A reader that locks through the authority loader (the old read).
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let locking = tokio::spawn({
        let (state, pool, stop, started) =
            (state.clone(), pool.clone(), stop.clone(), started.clone());
        async move {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                started.notify_one();
                let mut tx = pool.begin().await.unwrap();
                sqlx::query("SET LOCAL lock_timeout='250ms'")
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                let policy = aq_server::execution::authority::Policy::IdentityOnly;
                let read = aq_server::execution::authority::load_attempt_locked(
                    &state, &mut tx, node, attempt, policy,
                );
                assert!(
                    read.await.is_err(),
                    "the held attempt row times the locking read out"
                );
            }
        }
    });
    started.notified().await;
    let mut request = next_inventory(&c.request);
    let (status, _, body) = post_inventory(&c, &request).await;
    assert_eq!(status, 200, "{body}");
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    locking.await.unwrap();

    // Success case: the Swarm read loops on the same node and attempt.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (read, mut done) = tokio::sync::mpsc::unbounded_channel();
    let reader = tokio::spawn({
        let (app, stop) = (app.clone(), stop.clone());
        async move {
            let mut statuses = vec![];
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let (status, body) =
                    common::selection::call(&app, "/api/v1/swarm", None, "owner@localhost").await;
                statuses.push((
                    status.as_u16(),
                    body["data"]["server"]["running_agents"].clone(),
                ));
                let _ = read.send(());
            }
            statuses
        }
    });
    done.recv().await.unwrap();
    for _ in 0..5 {
        request = next_inventory(&request);
        let (status, _, body) = post_inventory(&c, &request).await;
        assert_eq!(status, 200, "{body}");
    }
    // One more read after the writes: the reads loop alongside them.
    while done.try_recv().is_ok() {}
    done.recv().await.unwrap();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let reads = reader.await.unwrap();
    drop(held);
    assert!(
        reads.len() >= 2,
        "the read looped while the writes ran: {reads:?}"
    );
    assert!(reads.iter().all(|r| *r == (200, json!(0))), "{reads:?}");
}

/// The credential check is FOR KEY SHARE: while a worker transaction holds it,
/// the node's inventory records and its heartbeat updates `last_seen_at`
/// without waiting. The heartbeat's row lock is taken NOWAIT first, so a
/// conflict fails the test at once instead of waiting.
#[tokio::test]
async fn inventory_and_heartbeat_complete_while_a_worker_transaction_holds_the_check() {
    let c = setup().await;
    record(&c, &c.request).await;
    let (state, pool) = (&c.c.env.env.state, &c.c.env.env.pool);
    let node = c.request.identity.node_id;
    let mut worker = pool.begin().await.unwrap();
    worker_api::lock_current_node(&mut worker, &auth(&c).await)
        .await
        .unwrap();
    let mut probe = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM nodes WHERE id=$1 FOR NO KEY UPDATE NOWAIT")
        .bind(node)
        .execute(&mut *probe)
        .await
        .expect("a heartbeat's row lock is compatible with the credential check");
    probe.rollback().await.unwrap();
    let heartbeat = json!({"worker_version": "0.1.0", "protocol_version": 1});
    let response = common::native_offer::post(
        state,
        &c.c.env.env.credential,
        "/v1/worker/heartbeat",
        serde_json::to_vec(&heartbeat).unwrap(),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    let next = next_inventory(&c.request);
    let (status, _, body) = loop {
        // A retryable 503 under load recorded nothing; the same request is posted again.
        let reply = post_inventory(&c, &next).await;
        if reply.0 != 503 {
            break reply;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    };
    assert_eq!(status, 200, "{body}");
    worker.commit().await.unwrap();
}

/// The sequence fence is the snapshot write itself: an inventory older than
/// the recorded one is `changed` (409), and the newer snapshot stays.
#[tokio::test]
async fn an_out_of_order_inventory_sequence_is_changed() {
    let c = setup().await;
    record(&c, &c.request).await;
    let newer = next_inventory(&next_inventory(&c.request));
    record(&c, &newer).await;
    let mut older = next_inventory(&c.request);
    older.operation_id = Uuid::new_v4();
    let error = inventory::record(&c.c.env.env.state, &auth(&c).await, &older)
        .await
        .unwrap_err();
    assert_eq!(error.status(), 409, "{error:?}");
    let sequence: i64 =
        sqlx::query_scalar("SELECT sequence FROM intelligence_node_snapshots WHERE node_id=$1")
            .bind(c.request.identity.node_id)
            .fetch_one(&c.c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(sequence as u64, newer.sequence);
}

/// Revocation commits without waiting for an open credential check (a stream
/// of checks cannot hold it off), refuses every later check, and its drain
/// waits for the open one: the drain's FOR UPDATE conflicts with it (55P03
/// NOWAIT) until that transaction ends, and then completes.
#[tokio::test]
async fn revoke_fences_an_open_credential_check() {
    let c = setup().await;
    let (state, pool) = (&c.c.env.env.state, &c.c.env.env.pool);
    let node = c.request.identity.node_id;
    // Authenticated before the revocation, as a request already in flight.
    let authenticated = auth(&c).await;
    let mut worker = pool.begin().await.unwrap();
    worker_api::lock_current_node(&mut worker, &authenticated)
        .await
        .unwrap();
    let now = (state.clock)();
    let mut revoke = pool.begin().await.unwrap();
    let revoked = aq_machine_control::revoke_machine(&mut revoke, &format!("node:{node}"), now)
        .await
        .unwrap();
    assert_eq!(revoked, [node]);
    revoke.commit().await.unwrap();
    let mut late = pool.begin().await.unwrap();
    let refused = worker_api::lock_current_node(&mut late, &authenticated).await;
    assert!(
        matches!(refused, Err(aq_server::error::AppError::CredentialRevoked)),
        "{refused:?}"
    );
    late.rollback().await.unwrap();
    let mut drain = pool.begin().await.unwrap();
    let blocked = sqlx::query("SELECT 1 FROM nodes WHERE id=$1 FOR UPDATE NOWAIT")
        .bind(node)
        .execute(&mut *drain)
        .await
        .unwrap_err();
    assert!(aq_machine_control::is_lock_timeout(&blocked), "{blocked:?}");
    drain.rollback().await.unwrap();
    worker.commit().await.unwrap();
    aq_machine_control::drain_revoked(pool, &[node], now)
        .await
        .unwrap();
}

#[tokio::test]
async fn inventory_rejects_unknown_template_qualification_reference() {
    let c = setup().await;
    let mut request = c.request.clone();
    let mut reference = aq_selection::harness_catalog::opencode_ollama_qualification();
    reference.digest = Digest::of(b"unknown route qualification");
    request
        .template_harness_qualifications
        .insert("opencode-ollama".into(), reference);
    request.ollama_models = vec!["qwen3.8:27b-96k".into(), "qwen3.5:9b".into()];
    let node = auth(&c).await;
    let result = common::retry::while_retryable(common::retry::busy, || {
        inventory::record(&c.c.env.env.state, &node, &request)
    })
    .await;
    assert!(matches!(
        result,
        Err(aq_server::error::AppError::Conflict(_))
    ));
}

#[tokio::test]
async fn magnitude_suggestions_require_a_current_worker_with_both_route_qualifications() {
    use aq_selection::harness_catalog::*;
    use common::selection::{call, replace_startup_registry};
    const MODEL: &str = "magnitude/hf:magnitudedev/Qwen4-35B-A3B-GGUF/NVFP4/Qwen4-35B-A3B-NVFP4-00001-of-00002.gguf";
    let mut c = setup().await;
    let state = &mut c.c.env.env.state;
    let mut config = (*state.config).clone();
    let mut registry = config.intelligence.as_ref().unwrap().config.clone();
    registry.revision += 1;
    let h = &mut registry.qualified_harnesses[0];
    h.harness = "opencode".into();
    h.cli_version = OPENCODE_VERSION.into();
    h.adapter.id = aq_admission::Text::new(OPENCODE_ADAPTER).unwrap();
    h.capabilities.push(aq_session_protocol::Capability {
        id: aq_admission::Text::new("aq.harness.container-confinement").unwrap(),
        version: 1,
    });
    replace_startup_registry(&mut config, registry.load().unwrap());
    state.config = std::sync::Arc::new(config);
    let app = aq_server::build_admin_router(state.clone());
    assert_eq!(
        call(
            &app,
            "/api/intelligence/register",
            Some(json!({})),
            "owner@localhost"
        )
        .await
        .0,
        200
    );
    let mut request = c.request.clone();
    request.ollama_models = vec!["qwen3.5:9b".into(), MODEL.into()];
    request
        .template_harness_qualifications
        .insert(OPENCODE_OLLAMA.into(), opencode_ollama_qualification());
    for qualified in [false, true, false] {
        if qualified {
            request.template_harness_qualifications.insert(
                OPENCODE_MAGNITUDE.into(),
                opencode_magnitude_qualification(),
            );
        } else {
            request
                .template_harness_qualifications
                .remove(OPENCODE_MAGNITUDE);
        }
        record(&c, &request).await;
        let (status, body) = call(
            &app,
            "/api/settings/model-suggestions",
            None,
            "owner@localhost",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let harnesses = body["harnesses"].as_array().unwrap();
        assert_eq!(harnesses.len(), 1, "{body}");
        assert_eq!(harnesses[0]["harness"], "opencode");
        let models = harnesses[0]["models"].as_array().unwrap();
        assert_eq!(models.len(), 1 + usize::from(qualified), "{body}");
        assert!(models.iter().all(|m| m["provider"] == "ollama"));
        assert!(models.iter().any(|m| m["model"] == "qwen3.5:9b"));
        assert_eq!(
            models
                .iter()
                .any(|m| m["model"] == MODEL && m["source"] == "Node Magnitude inventory"),
            qualified
        );
        request.sequence += 1;
        request.operation_id = Uuid::new_v4();
    }
}

/// A blocked retention backfill yields in 50 ms instead of holding a connection
/// indefinitely; an unrelated inventory commit still uses its reserved pool.
#[tokio::test]
async fn inventory_commits_while_retention_backfill_yields_and_retry_relists() {
    struct Tasks;
    #[async_trait::async_trait]
    impl aq_server::row_retention::TaskState for Tasks {
        async fn node(&self, _: Uuid, _: Uuid) -> anyhow::Result<Value> {
            Ok(json!({"task_state":"active","deleted":false,"retired":false}))
        }
    }
    let c = setup().await;
    let env = &c.c.env.env;
    let template_hex = "7".repeat(64);
    sqlx::query("INSERT INTO delegated_node_boots(node_id,boot_id,registration) VALUES($1,$2,$3)")
        .bind(env.node)
        .bind(c.request.identity.boot_id)
        .bind(json!({"backend":{"templates":[{"digest":template_hex}]}}))
        .execute(&env.pool)
        .await
        .unwrap();
    let accepted = record(&c, &c.request).await;
    let before: Value =
        sqlx::query_scalar("SELECT snapshot FROM intelligence_node_snapshots WHERE node_id=$1")
            .bind(env.node)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    assert!(!before["harnesses"].as_array().unwrap().is_empty());
    let mut held = env.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE retention_tasks IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    let backfill =
        aq_server::row_retention::collect(&env.pool, &Tasks, common::profiled::NOW as i64, 2);
    let next = next_inventory(&c.request);
    let (deferred, reply) = tokio::join!(
        tokio::time::timeout(std::time::Duration::from_secs(2), backfill),
        post_inventory(&c, &next),
    );
    let error = deferred
        .expect("retention must yield rather than wait indefinitely")
        .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<sqlx::Error>()
            .unwrap()
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("55P03")
    );
    assert_eq!(reply.0, 200, "{:?}", reply);
    held.rollback().await.unwrap();
    // A refused newer commit is atomic: it cannot erase the last accepted list.
    sqlx::raw_sql("CREATE FUNCTION fixture_inventory_busy() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'inventory contention fixture' USING ERRCODE='55P03'; END $$; CREATE TRIGGER zz_fixture_inventory_busy BEFORE INSERT OR UPDATE ON intelligence_node_snapshots FOR EACH ROW EXECUTE FUNCTION fixture_inventory_busy();")
        .execute(&env.pool).await.unwrap();
    let retry = next_inventory(&next);
    let (status, after, body) = post_inventory(&c, &retry).await;
    assert_eq!((status, after.as_deref()), (503, Some("1")), "{body}");
    assert_eq!(body["error"], "overloaded");
    let retained: Value =
        sqlx::query_scalar("SELECT snapshot FROM intelligence_node_snapshots WHERE node_id=$1")
            .bind(env.node)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    assert_eq!(retained["harnesses"], before["harnesses"]);
    let extra = aq_swarm::assemble::NodeExtra::load(
        &mut env.pool.acquire().await.unwrap(),
        &[env.node],
        &[],
        common::profiled::NOW,
    )
    .await
    .unwrap();
    assert_eq!(
        extra[0].sandbox_templates,
        vec![format!("sha256:{template_hex}")]
    );
    assert_eq!(retained["target"], before["target"]);
    assert!(retained["revision"].as_u64().unwrap() > accepted.inventory.revision);
    sqlx::raw_sql("DROP TRIGGER zz_fixture_inventory_busy ON intelligence_node_snapshots; DROP FUNCTION fixture_inventory_busy();")
        .execute(&env.pool).await.unwrap();
    let (status, _, body) = post_inventory(&c, &retry).await;
    assert_eq!(status, 200, "{body}");
    serde_json::from_value::<InventoryReceipt>(body)
        .unwrap()
        .validate_for(&retry)
        .unwrap();
    aq_server::row_retention::collect(&env.pool, &Tasks, common::profiled::NOW as i64, 2)
        .await
        .unwrap();
}

#[tokio::test]
async fn inventory_pool_exhaustion_is_typed_retryable_and_recovers() {
    use axum::response::IntoResponse;
    let c = setup().await;
    let authenticated = auth(&c).await;
    let pool = c.c.env.env.state.store.presence_pool_for_testing();
    let mut held = Vec::new();
    for _ in 0..pool.options().get_max_connections() {
        held.push(pool.acquire().await.unwrap());
    }
    let error = inventory::record(&c.c.env.env.state, &authenticated, &c.request)
        .await
        .unwrap_err();
    assert_eq!(error.to_api_error().error, "overloaded");
    let response = error.into_response();
    assert_eq!(response.status(), 503);
    assert_eq!(response.headers()["retry-after"], "1");
    drop(held);
    record(&c, &c.request)
        .await
        .validate_for(&c.request)
        .unwrap();
}
