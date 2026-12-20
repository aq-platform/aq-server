use super::*;
use aq_delivery::source_transport::files::Installation;
use aq_server::source_retention::gc::exports::reconcile as release_retentions;
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

pub(super) const BUNDLE: &[u8] = b"synthetic component bundle";

pub(super) fn bundle(f: &common::profiled::Fixture, operation: Uuid) -> PathBuf {
    let root = &f.state.source_retention.as_ref().unwrap().config.git_root;
    let artifact = root.join("artifacts").join(operation.to_string());
    fs::create_dir_all(&artifact).unwrap();
    let format = root.join("format.json");
    if !format.exists() {
        fs::write(
            format,
            json!({"format_version":1,"installation_id":Uuid::new_v4()}).to_string(),
        )
        .unwrap();
    }
    let operations = root.join("operations");
    fs::create_dir_all(&operations).unwrap();
    fs::write(operations.join(format!("{operation}.json")), json!({
        "version":1,"id":operation,"payload":{"operation":"artifact.export","params":{
            "caller_correlation":{"owner":"aq.profiled-base-v1","project_id":f.selection.lineage.project_id}
        }}
    }).to_string()).unwrap();
    fs::write(artifact.join("manifest.json"), b"manifest fixture").unwrap();
    artifact.join("objects.bundle")
}

#[tokio::test]
async fn release_deletes_the_bundle_and_repeated_deletion_is_a_noop() {
    let (f, request, _dir) = setup().await;
    let operation = request.operation_id;
    let owner = source_exports::orphans::own_operation(&f.state, operation)
        .await
        .unwrap();
    source_exports::reserve(&f.state, request).await.unwrap();
    let path = bundle(&f, operation);
    fs::write(&path, BUNDLE).unwrap();
    let git_root = &f.state.source_retention.as_ref().unwrap().config.git_root;
    let installation = Installation::open(git_root).unwrap();
    assert!(
        installation
            .delete_released_bundle(operation, Uuid::new_v4())
            .is_err()
    );
    f.time.store((NOW + 3_600_000) as i64, Ordering::SeqCst);

    assert_eq!(
        source_exports::orphans::reconcile(&f.state, false, "reaper")
            .await
            .unwrap()["items"],
        json!([])
    );
    assert!(path.is_file(), "a live operation owns the bundle");
    owner.rollback().await.unwrap();

    let preview = source_exports::orphans::reconcile(&f.state, true, "owner")
        .await
        .unwrap();
    assert_eq!(preview["items"][0]["released"], false);
    assert_eq!(preview["bundle_deletions"]["bundles"], 1);
    assert_eq!(preview["bundle_deletions"]["bytes"], BUNDLE.len());
    assert!(path.is_file());
    let removed = source_exports::orphans::reconcile(&f.state, false, "owner")
        .await
        .unwrap();
    assert_eq!(removed["items"][0]["released"], true);
    assert_eq!(removed["bundle_deletions"]["bundles"], 1);
    assert_eq!(removed["bundle_deletions"]["bytes"], BUNDLE.len());
    assert!(!path.exists());
    assert!(path.with_file_name("manifest.json").is_file());

    assert_eq!(
        installation
            .delete_released_bundle(operation, f.selection.lineage.project_id)
            .unwrap(),
        None
    );
    let repeated = source_exports::orphans::reconcile(&f.state, false, "reaper")
        .await
        .unwrap();
    assert_eq!(repeated["items"], json!([]));
    assert_eq!(repeated["bundle_deletions"]["bundles"], 0);
}

#[tokio::test]
async fn linked_bundle_waits_for_terminal_custody_after_claim_release() {
    let (f, request, _dir) = setup().await;
    let (peer, requests) = retention_peer(&f, &request).await;
    let attempt = f.profiled.offer.binding.attempt_id;
    let operation = request.operation_id;
    let Reservation::Pending(token) = source_exports::reserve(&f.state, request).await.unwrap()
    else {
        panic!("expected a new export");
    };
    let fact = synthetic_fact(&token);
    source_exports::finalize(&f.state, &token, &fact)
        .await
        .unwrap();
    let pool = f.db.pool().await;
    use aq_server::execution::authority::hot::HotState;
    let initial = HotState::from_compat(&f.profiled).unwrap();
    sqlx::query("INSERT INTO profiled_authority_hot VALUES($1,$2,1,1,0)")
        .bind(attempt)
        .bind(json!(initial))
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let manifest = source_exports::link_locked(
        &f.state,
        &mut tx,
        &f.profiled.offer.binding.session,
        source_exports::LinkEvidence::new(&token, &fact, &observation(&token, &fact)),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let path = bundle(&f, operation);
    fs::write(&path, BUNDLE).unwrap();
    let reap = || source_exports::orphans::reconcile(&f.state, false, "reaper");
    assert_eq!(reap().await.unwrap()["items"], json!([]));
    assert!(path.is_file());
    assert!(
        release_retentions(&f.state, false)
            .await
            .unwrap()
            .candidates
            .is_empty()
    );

    // Finishing execution and confirming custody still do not release the
    // export while delivery/settlement holds the task claim.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_authority_hot SET state=state || $2 WHERE attempt_id=$1")
        .bind(attempt)
        .bind(json!({
            "status":"finished",
            "stop":{"kind":"stopped","receipt":{"id":"fixture-stop","version":"1","digest":Digest::of(BUNDLE)}},
            "owner":{"guardian_id":Uuid::new_v4(),"launch_id":Uuid::new_v4(),"reservation_id":Uuid::new_v4()},
            "retention":{"kind":"retained","receipt":{
                "id":"aq.git-import-receipt/fixture","version":"1","digest":Digest::of(BUNDLE)
            }}
        }))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(reap().await.unwrap()["items"], json!([]));
    assert!(
        release_retentions(&f.state, false)
            .await
            .unwrap()
            .candidates
            .is_empty()
    );
    assert!(
        requests.lock().unwrap().is_empty(),
        "finished still holds its claim"
    );

    // A released claim also cannot substitute for confirmed custody.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(state,'{retention}', $2) WHERE attempt_id=$1")
        .bind(attempt).bind(json!({"kind":"pending"})).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(reap().await.unwrap()["items"], json!([]));
    assert!(
        path.is_file(),
        "custody is still pending after task release"
    );
    assert!(
        release_retentions(&f.state, false)
            .await
            .unwrap()
            .candidates
            .is_empty()
    );
    assert!(
        requests.lock().unwrap().is_empty(),
        "no Git release before settlement"
    );

    sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(state,'{retention}',$2) WHERE attempt_id=$1")
        .bind(attempt).bind(json!({"kind":"retained","receipt":{
            "id":"aq.git-import-receipt/fixture","version":"1","digest":Digest::of(BUNDLE)
        }})).execute(&pool).await.unwrap();
    let report = reap().await.unwrap();
    assert_eq!(report["items"][0]["released"], true);
    assert_eq!(report["bundle_deletions"]["bytes"], BUNDLE.len());
    assert!(!path.exists());
    assert_eq!(
        release_retentions(&f.state, false).await.unwrap().released,
        0,
        "lost Git reply"
    );
    let intent: serde_json::Value = sqlx::query_scalar(
        "SELECT request FROM source_export_retention_releases WHERE export_operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&pool)
    .await
    .unwrap();
    let confirmed: bool = sqlx::query_scalar(
        "SELECT released_at IS NOT NULL FROM source_export_retention_releases WHERE export_operation_id=$1",
    ).bind(operation).fetch_one(&pool).await.unwrap();
    assert!(!confirmed);
    f.time.store((NOW + 60_001) as i64, Ordering::SeqCst);
    let dry = release_retentions(&f.state, true).await.unwrap();
    assert_eq!(dry.candidates, vec![operation]);
    assert_eq!(
        requests.lock().unwrap().len(),
        3,
        "dry run performs no Git I/O"
    );
    // A new invocation has only the durable intent, just as after a restart.
    let retried = release_retentions(&f.state, false).await.unwrap();
    assert_eq!(retried.released, 1);
    {
        let all = requests.lock().unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[2], intent, "intent committed before dispatch");
        assert_eq!(all[3], intent, "uncertainty replays the same operation");
    }
    assert_eq!(
        release_retentions(&f.state, false).await.unwrap().released,
        0
    );
    assert_eq!(requests.lock().unwrap().len(), 4);
    let mut tx = pool.begin().await.unwrap();
    let history = source_exports::load_linked_locked(&mut tx, attempt)
        .await
        .unwrap();
    assert_eq!(history.manifest(), &manifest);
    tx.commit().await.unwrap();
    peer.abort();
}

type RetentionRequests = Arc<std::sync::Mutex<Vec<Value>>>;

#[tokio::test]
async fn migrated_transfer_retention_backlog_releases_with_the_same_guards() {
    let (mut f, request, _dir) = aq_server::test_support::with_store_profile(
        aq_server::test_support::migration("source_export_retention_releases") - 1,
        setup(),
    )
    .await;
    let operation = request.operation_id;
    let (peer, requests) = retention_peer(&f, &request).await;
    source_exports::reserve(&f.state, request).await.unwrap();
    let pool = f.db.pool().await;
    sqlx::query("UPDATE profiled_source_exports SET state='released',charged_bytes=0,released_at_ms=$2,release_actor='before_upgrade' WHERE operation_id=$1")
        .bind(operation).bind(NOW as i64).execute(&pool).await.unwrap();
    f.state.store = aq_server::store::Store::connect_with(f.db.options())
        .await
        .unwrap();
    let dry = release_retentions(&f.state, true).await.unwrap();
    assert_eq!(
        dry.candidates,
        vec![operation],
        "migration backfills existing releases"
    );
    assert!(requests.lock().unwrap().is_empty());
    // Never race a live exporter, even for an already released reservation.
    let owner = source_exports::orphans::own_operation(&f.state, operation)
        .await
        .unwrap();
    assert_eq!(
        release_retentions(&f.state, false).await.unwrap().released,
        0
    );
    assert!(requests.lock().unwrap().is_empty());
    owner.rollback().await.unwrap();
    f.time.store((NOW + 60_001) as i64, Ordering::SeqCst);
    assert_eq!(
        release_retentions(&f.state, false).await.unwrap().released,
        0,
        "lost reply"
    );
    f.time.store((NOW + 120_002) as i64, Ordering::SeqCst);
    assert_eq!(
        release_retentions(&f.state, false).await.unwrap().released,
        1
    );
    assert_eq!(requests.lock().unwrap().len(), 4);
    peer.abort();
}

async fn retention_peer(
    f: &common::profiled::Fixture,
    export: &source_exports::Request,
) -> (tokio::task::JoinHandle<()>, RetentionRequests) {
    retention_peer_with(f, export, Arc::default()).await
}

#[derive(Default)]
struct RetentionFaults {
    pending_export: bool,
    wrong_ref: bool,
    unconfirmed_release: bool,
}

#[tokio::test]
async fn transfer_retention_defers_pending_exports_mismatched_refs_and_unconfirmed_replies() {
    let (f, request, _dir) = setup().await;
    let operation = request.operation_id;
    let faults = Arc::new(std::sync::Mutex::new(RetentionFaults {
        pending_export: true,
        ..Default::default()
    }));
    let (peer, requests) = retention_peer_with(&f, &request, faults.clone()).await;
    source_exports::reserve(&f.state, request).await.unwrap();
    let pool = f.db.pool().await;
    sqlx::query("UPDATE profiled_source_exports SET state='released',charged_bytes=0,released_at_ms=$2,release_actor='offer_assembly' WHERE operation_id=$1")
        .bind(operation).bind(NOW as i64).execute(&pool).await.unwrap();
    assert_eq!(
        release_retentions(&f.state, false).await.unwrap().deferred,
        1
    );
    assert_eq!(
        requests.lock().unwrap().len(),
        1,
        "a pending export is not inspected or released"
    );
    {
        let mut faults = faults.lock().unwrap();
        faults.pending_export = false;
        faults.wrong_ref = true;
    }
    f.time.store((NOW + 60_001) as i64, Ordering::SeqCst);
    assert_eq!(
        release_retentions(&f.state, false).await.unwrap().deferred,
        1
    );
    let intent: Option<Value> = sqlx::query_scalar(
        "SELECT request FROM source_export_retention_releases WHERE export_operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        intent, None,
        "a mismatched ref must never become a release intent"
    );
    faults.lock().unwrap().wrong_ref = false;
    f.time.store((NOW + 120_002) as i64, Ordering::SeqCst);
    assert_eq!(
        release_retentions(&f.state, false).await.unwrap().deferred,
        1,
        "lost reply"
    );
    faults.lock().unwrap().unconfirmed_release = true;
    f.time.store((NOW + 180_003) as i64, Ordering::SeqCst);
    assert_eq!(
        release_retentions(&f.state, false).await.unwrap().deferred,
        1
    );
    let confirmed: bool = sqlx::query_scalar("SELECT released_at IS NOT NULL FROM source_export_retention_releases WHERE export_operation_id=$1")
        .bind(operation).fetch_one(&pool).await.unwrap();
    assert!(
        !confirmed,
        "a mismatched release operation is not confirmation"
    );
    faults.lock().unwrap().unconfirmed_release = false;
    f.time.store((NOW + 240_004) as i64, Ordering::SeqCst);
    assert_eq!(
        release_retentions(&f.state, false).await.unwrap().released,
        1
    );
    peer.abort();
}

async fn retention_peer_with(
    f: &common::profiled::Fixture,
    export: &source_exports::Request,
    faults: Arc<std::sync::Mutex<RetentionFaults>>,
) -> (tokio::task::JoinHandle<()>, RetentionRequests) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let export = export.clone();
    let listener = tokio::net::UnixListener::bind(
        &f.state.source_retention.as_ref().unwrap().config.git_socket,
    )
    .unwrap();
    let requests = RetentionRequests::default();
    let captured = requests.clone();
    let pool = f.db.pool().await;
    let peer = tokio::spawn(async move {
        let mut lost = false;
        let mut release_result: Option<Value> = None;
        let record = json!({"version":1,"id":export.operation_id,
            "repository_id":export.repository_id,"binding_generation":export.binding_generation,
            "generation":7,"state":"active","resource":"transfer",
            "release_operation":null,"release_reason":null,
            "refs":[{"name":format!("refs/aq-git/transfers/{}",export.operation_id),"oid":export.base.hex}]});
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            captured.lock().unwrap().push(req.clone());
            let mut reply = json!({"protocol_version":1,"request_id":req["request_id"],"ok":true});
            match req["operation"].as_str().unwrap() {
                "operation.show" => {
                    reply["result"] = json!({"id":export.operation_id,
                    "payload":{"operation":"artifact.export"},
                    "status":if faults.lock().unwrap().pending_export { "pending" } else { "complete" },
                    "phase":"complete","error":null})
                }
                "retention.inspect" => {
                    reply["result"] = record.clone();
                    if faults.lock().unwrap().wrong_ref {
                        reply["result"]["refs"][0]["oid"] = json!("b".repeat(40));
                    }
                }
                "retention.release" => {
                    let saved: Value = sqlx::query_scalar("SELECT request FROM source_export_retention_releases WHERE export_operation_id=$1")
                        .bind(export.operation_id).fetch_one(&pool).await.unwrap();
                    assert_eq!(saved, req);
                    assert_eq!(req["params"]["handle_id"], json!(export.operation_id));
                    assert_ne!(
                        req["params"]["handle_id"],
                        json!(export.source_retention_handle)
                    );
                    assert_eq!(req["params"]["expected_generation"], 7);
                    assert_eq!(req["params"]["refs"], record["refs"]);
                    assert_eq!(req["deadline_ms"], 10_000);
                    let released = release_result
                        .get_or_insert_with(|| {
                            let mut released = record.clone();
                            released["generation"] = json!(8);
                            released["state"] = json!("released");
                            released["release_operation"] = req["operation_id"].clone();
                            released["release_reason"] = req["params"]["reason"].clone();
                            released
                        })
                        .clone();
                    assert_eq!(
                        released["release_operation"], req["operation_id"],
                        "one mutation across replay"
                    );
                    if !std::mem::replace(&mut lost, true) {
                        continue; // The release committed, but its reply was lost.
                    }
                    reply["result"] = released;
                    reply["operation_id"] = req["operation_id"].clone();
                    reply["operation_state"] = json!("complete");
                    if faults.lock().unwrap().unconfirmed_release {
                        reply["result"]["release_operation"] = json!(Uuid::new_v4());
                    }
                }
                _ => panic!("unexpected Git request: {req}"),
            }
            let mut bytes = serde_json::to_vec(&reply).unwrap();
            bytes.push(b'\n');
            socket.get_mut().write_all(&bytes).await.unwrap();
        }
    });
    (peer, requests)
}

#[tokio::test]
async fn migrated_release_backlog_surfaces_failures_and_retries() {
    let (mut f, request, _dir) = aq_server::test_support::with_store_profile(
        aq_server::test_support::migration("profiled_source_bundle_deletions") - 1,
        setup(),
    )
    .await;
    let operation = request.operation_id;
    source_exports::reserve(&f.state, request).await.unwrap();
    let path = bundle(&f, operation);
    fs::write(&path, BUNDLE).unwrap();
    let now = (NOW + 3_600_000) as i64;
    f.time.store(now, Ordering::SeqCst);
    let pool = f.db.pool().await;
    sqlx::query(
        "UPDATE profiled_source_exports SET state='released',charged_bytes=0,
         released_at_ms=$2,release_actor='before_upgrade' WHERE operation_id=$1",
    )
    .bind(operation)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    f.state.store = aq_server::store::Store::connect_with(f.db.options())
        .await
        .unwrap();
    assert_eq!(diagnostics(&f).await["pending_deletions"], 1);
    assert_eq!(diagnostics(&f).await["bundle_count"], 1);
    assert_eq!(diagnostics(&f).await["bundle_bytes"], BUNDLE.len());

    let dry = source_exports::orphans::reconcile(&f.state, true, "owner")
        .await
        .unwrap();
    assert_eq!(dry["items"], json!([]));
    assert_eq!(dry["bundle_deletions"]["bytes"], BUNDLE.len());
    assert!(path.is_file());
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let failed = source_exports::orphans::reconcile(&f.state, false, "reaper")
        .await
        .unwrap();
    assert_eq!(failed["bundle_deletions"]["failed"], 1);
    let health = diagnostics(&f).await;
    assert_eq!(health["pending_deletions"], 1);
    assert_eq!(health["failed_deletions"], 1);
    assert_eq!(health["unreadable_entries"], 1);
    let (error, next): (String, i64) = sqlx::query_as(
        "SELECT last_error,retry_at_ms FROM profiled_source_bundle_deletions WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!error.is_empty());
    assert!(next > now);

    fs::remove_dir(&path).unwrap();
    fs::write(&path, BUNDLE).unwrap();
    f.time.store(next - 1, Ordering::SeqCst);
    source_exports::orphans::reconcile(&f.state, false, "reaper")
        .await
        .unwrap();
    assert!(path.exists());
    f.time.store(next, Ordering::SeqCst);
    let retried = source_exports::orphans::reconcile(&f.state, false, "reaper")
        .await
        .unwrap();
    assert_eq!(retried["bundle_deletions"]["bytes"], BUNDLE.len());
    assert!(!path.exists());
    let health = diagnostics(&f).await;
    assert_eq!(health["pending_deletions"], 0);
    assert_eq!(health["failed_deletions"], 0);
    assert_eq!(health["bundle_count"], 0);
}

#[tokio::test]
async fn owner_reconciliation_previews_and_requeues_a_late_bundle() {
    let (f, request, _dir) = setup().await;
    let operation = request.operation_id;
    source_exports::reserve(&f.state, request).await.unwrap();
    let path = bundle(&f, operation);
    f.time.store((NOW + 3_600_000) as i64, Ordering::SeqCst);
    assert_eq!(
        reconcile_as_owner(&f, json!({"dry_run": false})).await["bundle_deletions"]["already_absent"],
        1
    );

    // aq-git finished after the server released the reservation and saw
    // that no bundle was present yet.
    fs::write(&path, BUNDLE).unwrap();
    let unrelated = bundle(&f, Uuid::new_v4());
    fs::write(&unrelated, BUNDLE).unwrap();
    let preview = reconcile_as_owner(&f, json!({})).await;
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["bundle_deletions"]["bundles"], 1);
    assert_eq!(preview["bundle_deletions"]["bytes"], BUNDLE.len());
    assert!(path.is_file());
    assert_eq!(diagnostics(&f).await["pending_deletions"], 0);

    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let applied = reconcile_as_owner(&f, json!({"dry_run": false})).await;
    assert_eq!(applied["bundle_deletions"]["failed"], 1);
    assert_eq!(diagnostics(&f).await["pending_deletions"], 1);
    let retry: i64 = sqlx::query_scalar(
        "SELECT retry_at_ms FROM profiled_source_bundle_deletions WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&f.db.pool().await)
    .await
    .unwrap();
    fs::remove_dir(&path).unwrap();
    fs::write(&path, BUNDLE).unwrap();
    f.time.store(retry, Ordering::SeqCst);
    let retried = reconcile_as_owner(&f, json!({"dry_run": false})).await;
    assert_eq!(retried["bundle_deletions"]["bundles"], 1);
    assert_eq!(retried["bundle_deletions"]["bytes"], BUNDLE.len());
    assert!(!path.exists());
    assert!(unrelated.is_file());
}

async fn diagnostics(f: &common::profiled::Fixture) -> Value {
    platform_request(
        f,
        axum::http::Request::get("/api/platform/diagnostics")
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await["aq_git_bundles"]
        .clone()
}

async fn reconcile_as_owner(f: &common::profiled::Fixture, body: Value) -> Value {
    use axum::{body::Body, http::Request};
    platform_request(
        f,
        Request::post("/api/source-exports/orphans")
            .header("x-aq-request", "1")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

async fn platform_request(
    f: &common::profiled::Fixture,
    request: axum::http::Request<axum::body::Body>,
) -> Value {
    use axum::{body::to_bytes, http::StatusCode};
    use tower::ServiceExt;
    let response = aq_server::build_admin_router(f.state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1_048_576).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}
