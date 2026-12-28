//! Git LFS L9 repair: acknowledgement refusals, crash recovery, terminal
//! results and backup custody through the actual terminal result owner
//! (`results::record_pushed`, the worker route's own call), in the native
//! worker's order: retain the range, push the task ref, stop, report. The
//! deterministic local peer derives each range from a disposable Git
//! repository; receipts, results and backup references are real private
//! PostgreSQL state.
use super::lfs_checkpoints::{
    Fixture, commit_all, fixture_with, object, revision_two, secondary_bytes, track,
};
use super::*;
use crate::common::native_offer::{lfs_fixture_bytes, lfs_range};
use aq_admission::transport::{ProcessOutcome, StopReason};
use aq_server::error::AppError;
use aq_server::test_support::lfs_collect;
use std::sync::atomic::Ordering::SeqCst;

/// Revision 2 of the asset, then its revert: the head tree names only the
/// original asset. The range is retained before the task ref advances
/// (a staged candidate), and revision 2's bytes are uploaded under one
/// checkpoint operation. Returns (revision 2 commit, head, operation).
async fn reverted_history(f: &Fixture) -> (String, String, Uuid) {
    track(f.work.path(), &revision_two());
    let revision = commit_all(f.work.path(), "revision 2");
    git(f.work.path(), &["revert", "--no-edit", "HEAD"]);
    let head = git(f.work.path(), &["rev-parse", "HEAD"]);
    let operation = Uuid::new_v4();
    f.stage(&head).await;
    let (status, body) = f.negotiate(operation, &f.base, &head).await;
    assert_eq!(
        (status, body),
        (200, json!({"missing":[object(&revision_two())]}))
    );
    let (status, body) = f.put(operation, &f.base, &head, &revision_two()).await;
    assert_eq!((status, body), (200, object(&revision_two())));
    (revision, head, operation)
}

fn refusal(error: AppError) -> String {
    match error {
        AppError::WorkspaceSource(message) => message,
        other => panic!("expected a named workspace source refusal, got {other:?}"),
    }
}

fn key(f: &Fixture, bytes: &[u8]) -> (String, String) {
    (f.repository.to_string(), Digest::of(bytes).as_str().into())
}

#[tokio::test]
async fn acknowledgement_refuses_each_unverified_intermediate_object_and_keeps_work_and_receipt() {
    let f = fixture_with(true, false).await;
    let (_, head, operation) = reverted_history(&f).await;
    let v2 = revision_two();
    let digest = Digest::of(&v2);
    f.push(&head, &f.task_ref);
    let stopped = f.stop(StopReason::Completed).await;
    let report = f.report(&stopped, ProcessOutcome::Success);
    let receipts = f.all_receipts().await;
    assert_eq!(f.receipts().await.len(), 1);
    let peer = &f.c.case.lfs_peer;
    let store = |bytes: Option<Vec<u8>>| {
        let mut store = peer.store.lock().unwrap();
        match bytes {
            Some(bytes) => store.insert(key(&f, &v2), bytes),
            None => store.remove(&key(&f, &v2)),
        };
    };
    let mut corrupt = v2.clone();
    corrupt[0] ^= 1;
    // Each case refuses the actual terminal report, names the source, the
    // object and the checkpoint operation, and changes nothing.
    let cases: [(&str, &str); 4] = [
        ("missing", "is missing from central storage"),
        (
            "corrupt",
            "failed size or SHA-256 verification in central storage",
        ),
        (
            "unauthorized",
            "is not readable with the repository's central credential profile",
        ),
        ("wrong generation", "is no longer the central binding"),
    ];
    for (case, expected) in cases {
        match case {
            "missing" => store(None),
            "corrupt" => store(Some(corrupt.clone())),
            "unauthorized" => {
                peer.denied.lock().unwrap().insert(digest.as_str().into());
            }
            _ => peer.wrong_generation.store(true, SeqCst),
        }
        let message = refusal(f.record(&report, &head).await.unwrap_err());
        assert!(message.contains(expected), "{case}: {message}");
        for part in [
            f.repository.to_string(),
            "binding generation 1".into(),
            format!("{}..{head}", f.base),
            operation.to_string(),
        ] {
            assert!(message.contains(&part), "{case}: {part} in {message}");
        }
        if case != "wrong generation" {
            assert!(message.contains(digest.as_str()), "{case}: {message}");
            assert!(
                message.contains(&format!("({} bytes)", v2.len())),
                "{message}"
            );
        }
        assert_eq!(f.results().await, 0, "{case}");
        assert_eq!(f.all_receipts().await, receipts, "{case}");
        assert_eq!(git(&f.bare, &["rev-parse", &f.task_ref]), head, "{case}");
        // Restore verified central content and access for the next case.
        store(Some(v2.clone()));
        peer.denied.lock().unwrap().clear();
        peer.wrong_generation.store(false, SeqCst);
    }
    // The prior work and receipt are intact: the same report is accepted,
    // once, and the replay is the same result.
    f.record(&report, &head).await.unwrap();
    f.record(&report, &head).await.unwrap();
    assert_eq!(f.results().await, 1);
    assert_eq!(f.receipts().await.len(), 1);
    assert_eq!(f.ref_advances(), 1);
    // Every acknowledgement exchange named the checkpoint operation's range.
    let scope = json!({"attempt_id":f.attempt(),"operation_id":operation,"task_ref":f.task_ref,"base":f.base,"head":head});
    let checks: Vec<Value> = f.requests("source.lfs_checkpoint");
    assert!(checks.len() >= 6, "{checks:?}");
    for request in checks {
        assert_eq!(request["params"], json!({"checkpoint":scope}));
        assert_eq!(request["repository_id"], json!(f.repository));
        assert_eq!(request["expected_binding_generation"], 1);
    }
}

const FAIL_RECEIPTS: &str = "CREATE TRIGGER aq_test_crash BEFORE INSERT ON lfs_source_receipts FOR EACH ROW EXECUTE FUNCTION aq_test_crash()";
const FAIL_RESULTS: &str = "CREATE TRIGGER aq_test_crash BEFORE INSERT ON profiled_result_reports FOR EACH ROW EXECUTE FUNCTION aq_test_crash()";

/// A process failure at the next insert into the trigger's table.
async fn crash_at(f: &Fixture, trigger: &str) {
    sqlx::query("CREATE OR REPLACE FUNCTION aq_test_crash() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected crash'; END $$")
        .execute(f.pool())
        .await
        .unwrap();
    sqlx::query(trigger).execute(f.pool()).await.unwrap();
}

async fn recover(f: &Fixture, table: &str) {
    sqlx::query(&format!("DROP TRIGGER aq_test_crash ON {table}"))
        .execute(f.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn crashes_around_acceptance_persistence_and_response_converge_on_one_receipt_and_ref_advance()
 {
    let f = fixture_with(true, false).await;
    let v2 = revision_two();
    track(f.work.path(), &v2);
    commit_all(f.work.path(), "revision 2");
    git(f.work.path(), &["revert", "--no-edit", "HEAD"]);
    let head = git(f.work.path(), &["rev-parse", "HEAD"]);
    let operation = Uuid::new_v4();
    let candidate = f.stage(&head).await;
    assert_eq!(f.negotiate(operation, &f.base, &head).await.0, 200);
    // Before central Git acceptance: a cut-off upload commits nothing.
    let (status, _) = f
        .put_body(operation, &f.base, &head, &v2, v2[..v2.len() / 2].to_vec())
        .await;
    assert_eq!(status, 400);
    assert!(!f.stored(&v2));
    // After acceptance, before the receipt persists: the peer committed the
    // object and the server fails before its receipt commits.
    crash_at(&f, FAIL_RECEIPTS).await;
    let (status, _) = f.put(operation, &f.base, &head, &v2).await;
    assert_eq!(status, 500);
    assert!(f.stored(&v2));
    assert!(f.receipts().await.is_empty());
    assert_eq!(
        *f.c.case.lfs_peer.checkpoint_uploads.lock().unwrap(),
        [operation]
    );
    // The negotiation replay after restart also cannot persist yet.
    assert_eq!(f.negotiate(operation, &f.base, &head).await.0, 500);
    recover(&f, "lfs_source_receipts").await;
    // The replay persists the receipt without sending bytes again; a lost
    // response after persistence replays to the same receipt.
    for _ in 0..3 {
        let (status, body) = f.put(operation, &f.base, &head, &v2).await;
        assert_eq!((status, body), (200, object(&v2)));
    }
    let (status, body) = f.negotiate(operation, &f.base, &head).await;
    assert_eq!((status, body), (200, json!({"missing":[]})));
    assert_eq!(
        *f.c.case.lfs_peer.checkpoint_uploads.lock().unwrap(),
        [operation]
    );
    let receipts = f.receipts().await;
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].0, Some(operation));
    assert_eq!(receipts[0].3, Some(candidate));

    // One ref advance, then the terminal report: a crash before the result
    // persists, a recovery and a lost response all converge on one result.
    f.push(&head, &f.task_ref);
    let stopped = f.stop(StopReason::Completed).await;
    let report = f.report(&stopped, ProcessOutcome::Success);
    crash_at(&f, FAIL_RESULTS).await;
    assert!(f.record(&report, &head).await.is_err());
    assert_eq!(f.results().await, 0);
    recover(&f, "profiled_result_reports").await;
    for _ in 0..2 {
        f.record(&report, &head).await.unwrap();
    }
    assert_eq!(f.results().await, 1);
    assert_eq!(f.receipts().await.len(), 1);
    assert_eq!(f.ref_advances(), 1);
    assert_eq!(git(&f.bare, &["rev-parse", &f.task_ref]), head);
}

#[tokio::test]
async fn terminal_results_follow_cancellation_ordinary_and_read_only_paths() {
    // Ordinary: a plain result through the full terminal owner makes no LFS
    // exchange and records no receipt.
    let f = fixture_with(false, false).await;
    std::fs::write(f.work.path().join("README"), "ordinary edit\n").unwrap();
    let plain = commit_all(f.work.path(), "ordinary");
    f.push(&plain, &f.task_ref);
    let stopped = f.stop(StopReason::Completed).await;
    f.record(&f.report(&stopped, ProcessOutcome::Success), &plain)
        .await
        .unwrap();
    assert_eq!(f.results().await, 1);
    assert!(f.c.case.lfs_peer.requests.lock().unwrap().is_empty());
    assert!(f.all_receipts().await.is_empty());
    drop(f);

    // Cancelled: the worker gets the terminal `execution cancelled` answer
    // (no retry), nothing is acknowledged and the pushed work stays.
    let f = fixture_with(true, false).await;
    track(f.work.path(), &revision_two());
    let head = commit_all(f.work.path(), "revision 2");
    f.push(&head, &f.task_ref);
    assert_eq!(f.negotiate(Uuid::new_v4(), &f.base, &head).await.0, 200);
    let stopped = f.stop(StopReason::Cancellation).await;
    let (status, body) = crate::common::native_cancellation::cancel(
        &f.c.case.env.env.state,
        f.attempt(),
        Uuid::new_v4(),
        "owner cancelled",
    )
    .await;
    assert!(status.is_success(), "{body}");
    let report = f.report(&stopped, ProcessOutcome::Cancelled);
    for _ in 0..2 {
        assert!(matches!(
            f.record(&report, &head).await,
            Err(AppError::ExecutionCancelled)
        ));
    }
    assert_eq!(f.results().await, 0);
    assert!(f.all_receipts().await.is_empty());
    assert_eq!(git(&f.bare, &["rev-parse", &f.task_ref]), head);
    drop(f);

    // Read-only: every admitted inventory, the read-only sibling included,
    // is reauthorized and checked before the parent is acknowledged.
    let f = fixture_with(true, true).await;
    let secondary = f.secondary.as_ref().unwrap();
    let (_, head, operation) = reverted_history(&f).await;
    f.push(&head, &f.task_ref);
    let stopped = f.stop(StopReason::Completed).await;
    let report = f.report(&stopped, ProcessOutcome::Success);
    let sha = Digest::of(&secondary.bytes);
    f.c.case
        .lfs_peer
        .denied
        .lock()
        .unwrap()
        .insert(sha.as_str().into());
    let message = refusal(f.record(&report, &head).await.unwrap_err());
    assert!(
        message.contains(&secondary.repository.to_string())
            && message.contains(sha.as_str())
            && message.contains("upstream access denied"),
        "{message}"
    );
    assert_eq!(f.results().await, 0);
    f.c.case.lfs_peer.denied.lock().unwrap().clear();
    f.record(&report, &head).await.unwrap();
    assert_eq!(f.results().await, 1);
    let mut kinds: Vec<(String, Uuid)> = f
        .all_receipts()
        .await
        .into_iter()
        .map(|(kind, repository, _)| (kind, repository))
        .collect();
    kinds.sort();
    let mut expected = vec![
        ("checkpoint".to_owned(), f.repository),
        ("inventory".to_owned(), f.repository),
        ("inventory".to_owned(), secondary.repository),
    ];
    expected.sort();
    assert_eq!(kinds, expected);
    assert_eq!(f.receipts().await[0].0, Some(operation));
}

async fn owner(f: &Fixture, path: &str, body: Value) -> (u16, Value) {
    let response = aq_server::build_admin_router(f.c.case.env.env.state.clone())
        .oneshot(
            Request::post(path)
                .header("content-type", "application/json")
                .header("x-aq-dev-email", "owner@localhost")
                .header("X-AQ-Request", "1")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes))),
    )
}

fn secondary_key(f: &Fixture) -> (String, String) {
    let secondary = f.secondary.as_ref().unwrap();
    (
        secondary.repository.to_string(),
        Digest::of(&secondary.bytes).as_str().into(),
    )
}

#[tokio::test]
async fn read_only_secondary_asset_is_never_a_parent_edit() {
    let f = fixture_with(true, true).await;
    let secondary = f.secondary.as_ref().unwrap();
    let bytes = secondary.bytes.clone();
    track(f.work.path(), &revision_two());
    let head = commit_all(f.work.path(), "revision 2");
    f.stage(&head).await;
    let operation = Uuid::new_v4();
    assert_eq!(f.negotiate(operation, &f.base, &head).await.0, 200);
    // The secondary asset is outside the parent's range: refused before any
    // byte reaches the peer.
    assert_eq!(f.put(operation, &f.base, &head, &bytes).await.0, 403);
    // The read-only source names no range of its own, for its own object.
    let sibling = format!(
        "/v1/git/grants/{}/workspaces/lfs/{}/checkpoint",
        f.attempt(),
        secondary.repository
    );
    let range =
        json!({"operation_id":operation,"binding_generation":1,"base":secondary.head,"head":head});
    assert_eq!(
        f.send("POST", &sibling, serde_json::to_vec(&range).unwrap())
            .await
            .0,
        403
    );
    let put = format!(
        "{sibling}/{}?operation_id={operation}&binding_generation=1&base={}&head={head}&size={}",
        Digest::of(&bytes).as_str(),
        secondary.head,
        bytes.len()
    );
    assert_eq!(f.send("PUT", &put, bytes.clone()).await.0, 403);
    let uploads = f.requests("source.lfs_checkpoint_put");
    assert!(uploads.is_empty(), "{uploads:?}");
    assert!(!f.stored(&bytes));
    // The independently authorized read-only view still serves the asset.
    let read = format!(
        "/v1/git/grants/{}/workspaces/lfs/{}/{}/object?binding_generation=1&checkout_head={}&size={}",
        f.attempt(),
        secondary.repository,
        Digest::of(&bytes).as_str(),
        secondary.head,
        bytes.len()
    );
    let (status, served) = get(&f.c.case, &read).await;
    assert_eq!(status, 200);
    assert_eq!(served, bytes);
}

#[tokio::test]
async fn backup_custody_keeps_secondary_bytes_until_the_final_reference_expires() {
    let f = fixture_with(true, true).await;
    let secondary_repository = f.secondary.as_ref().unwrap().repository;
    let (_, head, _) = reverted_history(&f).await;
    f.push(&head, &f.task_ref);
    let stopped = f.stop(StopReason::Completed).await;
    f.record(&f.report(&stopped, ProcessOutcome::Success), &head)
        .await
        .unwrap();
    let state = &f.c.case.env.env.state;
    let now = (state.clock)().timestamp_millis();
    let task = f.c.case.env.lineage.task_id;
    let capture = |backup: Uuid, operation: Uuid, expires: i64| json!({"operation_id":operation,"backup_id":backup,"task_id":task,"expires_at_ms":expires});
    // Two backups capture the task's existing custody receipts: the
    // checkpoint range, the base inventory and the read-only sibling.
    let (early, late, op) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (status, captured) = owner(
        &f,
        "/api/source-retention/lfs-backups",
        capture(early, op, now + 60_000),
    )
    .await;
    assert_eq!(status, 200, "{captured}");
    assert_eq!(captured["references"].as_array().unwrap().len(), 3);
    assert!(
        captured["references"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["repository_id"] == json!(secondary_repository) && r["kind"] == "inventory")
    );
    // The same operation replays; another request under it is refused.
    let (status, replay) = owner(
        &f,
        "/api/source-retention/lfs-backups",
        capture(early, op, now + 60_000),
    )
    .await;
    assert_eq!((status, &replay), (200, &captured));
    let (status, _) = owner(
        &f,
        "/api/source-retention/lfs-backups",
        capture(early, op, now + 1),
    )
    .await;
    assert_eq!(status, 409);
    let (status, _) = owner(
        &f,
        "/api/source-retention/lfs-backups",
        capture(late, Uuid::new_v4(), now + 120_000),
    )
    .await;
    assert_eq!(status, 200);

    // Every other consumer releases (the task's own receipts finish), the
    // first worker is gone and the upstream is offline: the sweep keeps
    // every object the backups reference.
    sqlx::query("UPDATE lfs_source_receipts SET released_at_ms=1 WHERE task_id=$1")
        .bind(task)
        .execute(f.pool())
        .await
        .unwrap();
    f.c.case.lfs_peer.upstream_offline.store(true, SeqCst);
    assert_eq!(lfs_collect(state).await.unwrap(), 0);
    assert!(f.requests("source.lfs_release").is_empty());
    let held = |f: &Fixture| {
        f.c.case
            .lfs_peer
            .store
            .lock()
            .unwrap()
            .contains_key(&secondary_key(f))
    };
    assert!(held(&f));

    // Restore rechecks each exact source and reads every object back,
    // verified independently, from central custody alone.
    let reads = f.c.case.lfs_peer.reads.load(SeqCst);
    let restore = format!("/api/source-retention/lfs-backups/{late}/restore");
    let (status, restored) = owner(&f, &restore, json!({})).await;
    assert_eq!(status, 200, "{restored}");
    let objects: usize = restored["restored"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["objects"].as_array().unwrap().len())
        .sum();
    // v1 and v2 for the range, v1 for the base, the secondary asset.
    assert_eq!(objects, 4);
    assert_eq!(f.c.case.lfs_peer.reads.load(SeqCst) - reads, 4);
    // A corrupted central copy fails the restore with its identity.
    let good = f.c.case.lfs_peer.store.lock().unwrap()[&secondary_key(&f)].clone();
    let mut bad = good.clone();
    bad[1] ^= 1;
    f.c.case
        .lfs_peer
        .store
        .lock()
        .unwrap()
        .insert(secondary_key(&f), bad);
    let (status, refused) = owner(&f, &restore, json!({})).await;
    assert_eq!(status, 409, "{refused}");
    let text = refused.to_string();
    assert!(
        text.contains(&secondary_repository.to_string()) && text.contains(&secondary_key(&f).1),
        "{text}"
    );
    f.c.case
        .lfs_peer
        .store
        .lock()
        .unwrap()
        .insert(secondary_key(&f), good);

    // The earlier backup expires: the later one still holds the bytes.
    let clock = &f.c.clock;
    clock.store(now + 90_000, SeqCst);
    assert_eq!(lfs_collect(state).await.unwrap(), 0);
    assert!(held(&f));
    let (status, _) = owner(
        &f,
        &format!("/api/source-retention/lfs-backups/{early}/restore"),
        json!({}),
    )
    .await;
    assert_eq!(status, 404);
    // The final reference expires: the bytes are released once.
    clock.store(now + 130_000, SeqCst);
    assert!(lfs_collect(state).await.unwrap() >= 1);
    assert!(!held(&f));
    let released: Vec<Value> = f
        .requests("source.lfs_release")
        .into_iter()
        .filter(|r| r["repository_id"] == json!(secondary_repository))
        .collect();
    assert_eq!(released.len(), 1);
    assert_eq!(
        released[0]["params"]["objects"],
        json!([{"sha256":secondary_key(&f).1,"size":secondary_bytes().len()}])
    );
    assert_eq!(lfs_collect(state).await.unwrap(), 0);
    let (status, _) = owner(&f, &restore, json!({})).await;
    assert_eq!(status, 404);
    // Nothing current is left to back up.
    let (status, _) = owner(
        &f,
        "/api/source-retention/lfs-backups",
        capture(Uuid::new_v4(), Uuid::new_v4(), now + 300_000),
    )
    .await;
    assert_eq!(status, 404);
}

/// The stopped predecessor's retained and quiescent owner facts (the actual
/// stop is kept), so the ordinary replacement can offer a successor.
async fn quiesce(f: &Fixture) {
    use aq_server::execution::{
        authority::hot::HotState,
        profiled::{Effects, Retention},
    };
    let mut tx = f.pool().begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let hot: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(f.attempt())
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    let mut hot: HotState = serde_json::from_value(hot).unwrap();
    let artifact = |id: &str| crate::common::profiled::artifact(id, id.as_bytes());
    hot.retention = Retention::Retained {
        receipt: artifact("synthetic-retained"),
    };
    hot.effects = Effects::Quiescent {
        receipt: artifact("synthetic-effects"),
    };
    sqlx::query("UPDATE profiled_authority_hot SET state=$2 WHERE attempt_id=$1")
        .bind(f.attempt())
        .bind(json!(hot))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn second_worker_reads_both_retained_revisions_with_first_worker_and_upstream_offline() {
    let f = fixture_with(true, false).await;
    let (revision, head, operation) = reverted_history(&f).await;
    let (v1, v2) = (lfs_fixture_bytes(), revision_two());
    f.push(&head, &f.task_ref);
    let stopped = f.stop(StopReason::Completed).await;
    f.record(&f.report(&stopped, ProcessOutcome::Failed), &head)
        .await
        .unwrap();
    quiesce(&f).await;
    let first = f.attempt();
    let repository = f.repository;
    let bare = f.bare.clone();
    // The first worker is gone: only its task ref and central custody stay.
    let Fixture { c, work, .. } = f;
    drop(work);
    let case = c.case;
    // The successor's checkout is the task ref; its inventory names the
    // head tree's asset only (revision 2 was reverted).
    let descriptor = install_inventory(&case, repository, &head, vec![], true).unwrap();
    // The owner retries the task: the ordinary replacement releases the
    // predecessor's claim, and the successor's git grant leases the task ref.
    let mut case = case;
    crate::native_offers::holds::owner_actions(&mut case).await;
    let (status, receipt) =
        crate::native_offers::holds::retry_with(&case, Uuid::new_v4(), None, false).await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
    let offer = feature_offer(&case, true).await;
    let second = setup_from(case, offer).await;
    let attempt = second.request.binding.attempt_id;
    assert_ne!(attempt, first);
    grant(&second).await.unwrap();
    let (status, plan) = get(
        &second.case,
        &format!("/v1/git/grants/{attempt}/workspaces"),
    )
    .await;
    assert_eq!(status, 200);
    let plan: Value = serde_json::from_slice(&plan).unwrap();
    assert_eq!(plan["primary_lfs_v1"], descriptor);
    // The upstream is offline: every byte comes from central custody.
    second.case.lfs_peer.upstream_offline.store(true, SeqCst);
    let read = |bytes: &[u8]| {
        format!(
            "/v1/git/grants/{attempt}/workspaces/lfs/{repository}/{}/object?binding_generation=1&checkout_head={head}&size={}",
            Digest::of(bytes).as_str(),
            bytes.len()
        )
    };
    // The head revision's asset (manifest member) and the reverted
    // intermediate revision's asset (named by the retained checkpoint).
    for bytes in [&v1, &v2] {
        let (status, served) = get(&second.case, &read(bytes)).await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&served));
        assert_eq!(Digest::of(&served), Digest::of(bytes));
        assert_eq!(served.len(), bytes.len());
    }
    // Both retained revisions are fully materializable from those bytes.
    for commit in [&revision, &head] {
        let tree = lfs_range(&bare, &format!("{commit}~1"), commit).unwrap();
        for sha in tree.keys() {
            assert!(
                [Digest::of(&v1), Digest::of(&v2)]
                    .iter()
                    .any(|d| d.as_str() == sha)
            );
        }
    }
    // An object of no retained range stays refused.
    let (status, _) = get(&second.case, &read(b"other asset")).await;
    assert_eq!(status, 403);
    // Central loss of the intermediate object is named, not refetched.
    second
        .case
        .lfs_peer
        .store
        .lock()
        .unwrap()
        .remove(&(repository.to_string(), Digest::of(&v2).as_str().into()));
    let (status, body) = get(&second.case, &read(&v2)).await;
    assert_eq!(status, 409, "{}", String::from_utf8_lossy(&body));
    assert!(String::from_utf8_lossy(&body).contains(&operation.to_string()));
}
