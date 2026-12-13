use super::*;
use aq_delivery::source_transport::files::Installation;
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

const BUNDLE: &[u8] = b"synthetic component bundle";

fn bundle(f: &common::profiled::Fixture, operation: Uuid) -> PathBuf {
    let root = &f.state.source_retention.as_ref().unwrap().config.git_root;
    let artifact = root.join("artifacts").join(operation.to_string());
    fs::create_dir_all(&artifact).unwrap();
    fs::write(
        root.join("format.json"),
        json!({"format_version":1,"installation_id":Uuid::new_v4()}).to_string(),
    )
    .unwrap();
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

    // Seed the projection of a finished attempt whose task claim is released.
    // The retention owner has yet to confirm custody.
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
    sqlx::query("UPDATE profiled_authority_hot SET state=state || $2 WHERE attempt_id=$1")
        .bind(attempt)
        .bind(json!({
            "status":"finished",
            "stop":{"kind":"stopped","receipt":{"id":"fixture-stop","version":"1","digest":Digest::of(BUNDLE)}},
            "owner":{"guardian_id":Uuid::new_v4(),"launch_id":Uuid::new_v4(),"reservation_id":Uuid::new_v4()},
            "retention":{"kind":"pending"}
        }))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(reap().await.unwrap()["items"], json!([]));
    assert!(
        path.is_file(),
        "custody is still pending after task release"
    );

    sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(state,'{retention}',$2) WHERE attempt_id=$1")
        .bind(attempt).bind(json!({"kind":"retained","receipt":{
            "id":"aq.git-import-receipt/fixture","version":"1","digest":Digest::of(BUNDLE)
        }})).execute(&pool).await.unwrap();
    let report = reap().await.unwrap();
    assert_eq!(report["items"][0]["released"], true);
    assert_eq!(report["bundle_deletions"]["bytes"], BUNDLE.len());
    assert!(!path.exists());
    let mut tx = pool.begin().await.unwrap();
    let history = source_exports::load_linked_locked(&mut tx, attempt)
        .await
        .unwrap();
    assert_eq!(history.manifest(), &manifest);
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn released_backlog_surfaces_failures_and_retries_after_the_file_is_fixed() {
    let (f, request, _dir) = setup().await;
    let operation = request.operation_id;
    source_exports::reserve(&f.state, request).await.unwrap();
    let path = bundle(&f, operation);
    fs::write(&path, BUNDLE).unwrap();
    let now = (NOW + 3_600_000) as i64;
    f.time.store(now, Ordering::SeqCst);
    let mut without_git = f.state.clone();
    without_git.source_retention = None;
    source_exports::orphans::reconcile(&without_git, false, "reaper")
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
    let pool = f.db.pool().await;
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

async fn diagnostics(f: &common::profiled::Fixture) -> Value {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let response = aq_server::build_admin_router(f.state.clone())
        .oneshot(
            Request::get("/api/platform/diagnostics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1_048_576).await.unwrap()).unwrap();
    body["aq_git_bundles"].clone()
}
