mod guarded;

use super::*;
use aq_server::profiled_execution::disposition::source_loss::{CustodyReport, record_custody};
use std::sync::{Arc, Mutex};

async fn stopped_attempt() -> (Fixture, aq_admission::started::Request) {
    use aq_admission::{ObjectFormat, ObjectId, SourceAdmission, SourceSelection};
    let mut f = common::profiled::fixture().await;
    let admission = SourceAdmission {
        schema_version: 1,
        project_id: f.selection.lineage.project_id,
        project_revision: 1,
        repository_id: f.profiled.source.repository_id,
        repository_binding_generation: 1,
        policy: common::profiled::artifact("synthetic-source-policy", b"immutable-base-policy"),
        selection: SourceSelection::Immutable {
            object: ObjectId {
                format: ObjectFormat::Sha1,
                hex: f.profiled.source.base.hex.clone(),
            },
        },
        resolved_object: ObjectId {
            format: ObjectFormat::Sha1,
            hex: f.profiled.source.base.hex.clone(),
        },
        observed_at_ms: common::profiled::NOW,
        expires_at_ms: common::profiled::NOW + 30000,
    };
    let source = f.profiled.offer.manifest.bindings.source.clone();
    let spec = common::source_exports::typed_spec(&mut f, &admission, &source);
    let (f, start) = common::native_started::setup_fixture(f, true, true, Some(&spec)).await;
    let auth = context(&f).await;
    started::record(&f.state, &auth, &start).await.unwrap();
    stopped::record(&f.state, &auth, &stop_request(&start))
        .await
        .unwrap();
    (f, start)
}

async fn custody(
    f: &Fixture,
    start: &aq_admission::started::Request,
    present: bool,
) -> CustodyReport {
    let stop: String = sqlx::query_scalar("SELECT encode(sha256(receipt_bytes),'hex') FROM profiled_stopped_receipts WHERE attempt_id=$1")
        .bind(start.binding.attempt_id).fetch_one(&f.db.pool().await).await.unwrap();
    let observed = f.time.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let report = CustodyReport {
        operation_id: Uuid::new_v4(),
        binding: start.binding.clone(),
        boot_id: f.node.boot_id,
        stop_receipt_digest: stop,
        observed_at_ms: observed,
        worktree_present: present,
        sandbox_present: false,
        checkpoints_present: false,
    };
    let (status, body) = post_custody(f, &report, Some(&f.credential)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    report
}

async fn post_custody(
    f: &Fixture,
    report: &CustodyReport,
    credential: Option<&str>,
) -> (StatusCode, Value) {
    let mut request = Request::post("/v1/worker/profiled/source-custody")
        .header("content-type", "application/json");
    if let Some(credential) = credential {
        request = request.header("authorization", format!("Bearer {credential}"));
    }
    let response = aq_server::build_worker_router(f.state.clone())
        .oneshot(request.body(Body::from(json!(report).to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 16384).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn dispose(
    f: &Fixture,
    attempt: Uuid,
    operation: Uuid,
    custody: Uuid,
) -> (StatusCode, Value) {
    let response = aq_server::build_admin_router(f.state.clone())
        .oneshot(
            Request::post(format!(
                "/api/execution/attempts/{attempt}/source-loss-disposition"
            ))
            .header("content-type", "application/json")
            .header("x-aq-dev-email", "owner@localhost")
            .header("X-AQ-Request", "1")
            .body(Body::from(
                json!({"operation_id":operation,
                "reason":"verified source loss", "custody_operation_id":custody})
                .to_string(),
            ))
            .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 16384).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

// A synthetic aq-git ref owner; PostgreSQL and authenticated disposition routes are real.
async fn central(
    f: &mut Fixture,
    start: &aq_admission::started::Request,
) -> (
    tempfile::TempDir,
    Arc<Mutex<Option<String>>>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let pool = f.db.pool().await;
    let spec: Value =
        sqlx::query_scalar("SELECT execution_spec FROM profiled_launches WHERE attempt_id=$1")
            .bind(start.binding.attempt_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let task_ref = format!("refs/heads/aq/{}", f.selection.lineage.task_id);
    sqlx::query("INSERT INTO delivery_git_grants(attempt_id,repository_id,base,task_ref) VALUES($1,$2,$3,$4)")
        .bind(start.binding.attempt_id).bind(Uuid::parse_str(spec["source"]["repository_id"].as_str().unwrap()).unwrap())
        .bind(spec["source"]["resolved_object"]["hex"].as_str().unwrap()).bind(&task_ref).execute(&pool).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("git.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    f.state.source_retention = Some(Arc::new(
        aq_server::source_retention::Runtime::new(
            aq_server::source_retention::SourceRetentionConfig {
                keep_per_task: 2,
                max_age: 86400,
                git_socket: socket,
                git_root: dir.path().join("git"),
                staging_root: dir.path().join("stage"),
                bulk_concurrency: 1,
                incomplete_ttl_secs: 60,
                git_deadline_ms: 30000,
            },
        )
        .unwrap(),
    ));
    let head = Arc::new(Mutex::new(None::<String>));
    let shown = head.clone();
    let try_ref = format!(
        "{}{}",
        aq_delivery::git_grant::TRY_PREFIX,
        start.binding.attempt_id
    );
    let peer = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["operation"], "ref.show");
            let reference = &req["params"]["ref"];
            let oid = if reference == &task_ref {
                shown.lock().unwrap().clone()
            } else {
                assert_eq!(reference, &try_ref);
                Some("e".repeat(40))
            };
            let oid = oid.map(|hex| json!({"algorithm":"sha1","hex":hex}));
            let reply = json!({"protocol_version":1,"request_id":req["request_id"],"ok":true,
                "result":{"ref":reference,"oid":oid}});
            reader
                .get_mut()
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
    });
    (dir, head, peer)
}

#[tokio::test]
async fn absent_source_disposes_once_before_fresh_admission_and_replays_after_restart() {
    let (mut f, start) = stopped_attempt().await;
    let (_dir, _head, peer) = central(&mut f, &start).await;
    let report = custody(&f, &start, false).await;
    let attempt = start.binding.attempt_id;
    let op = Uuid::new_v4();
    let (a, b) = tokio::join!(
        dispose(&f, attempt, op, report.operation_id),
        dispose(&f, attempt, op, report.operation_id)
    );
    assert_eq!(a.0, 200, "{a:?}");
    assert_eq!(a, b);
    assert_eq!(a.1["source_loss"]["effects"], "reconciled");
    assert_eq!(a.1["source_loss"]["central_head"], Value::Null);
    assert!(!held(&f, attempt).await);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM profiled_stopped_dispositions WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&f.db.pool().await)
    .await
    .unwrap();
    assert_eq!(count, 1);
    assert_eq!(
        replacement::assess_task(&f.state, f.selection.lineage.task_id, common::profiled::NOW)
            .await
            .unwrap(),
        replacement::Assessment::Fresh
    );
    f.state.store = aq_server::store::Store::connect_with(f.db.options())
        .await
        .unwrap();
    assert_eq!(dispose(&f, attempt, op, report.operation_id).await, a);
    assert_eq!(
        dispose(&f, attempt, Uuid::new_v4(), report.operation_id)
            .await
            .0,
        409
    );
    assert_eq!(dispose(&f, attempt, op, Uuid::new_v4()).await.0, 409);
    // The unguarded operation cannot replay a guarded receipt.
    assert_eq!(
        call(
            &f,
            attempt,
            "POST",
            json!({"operation_id":op,"reason":"verified source loss"}),
            "owner@localhost"
        )
        .await
        .0,
        409
    );
    peer.abort();
}

#[tokio::test]
async fn local_material_refuses_disposition_but_effect_reconciliation_survives() {
    let (f, start) = stopped_attempt().await;
    let report = custody(&f, &start, true).await;
    let attempt = start.binding.attempt_id;
    assert_eq!(
        dispose(&f, attempt, Uuid::new_v4(), report.operation_id)
            .await
            .0,
        409
    );
    assert!(held(&f, attempt).await);
    let hot = state(&f, &start).await;
    assert_eq!(hot["effects"]["kind"], "quiescent");
    assert_ne!(hot["retention"]["kind"], "retained");
    assert_eq!(
        record_custody(&f.state, &context(&f).await, &report)
            .await
            .unwrap(),
        json!(report)
    );
}

#[tokio::test]
async fn central_material_wins_and_transport_failure_never_means_absent() {
    let (mut f, start) = stopped_attempt().await;
    let (_dir, head, peer) = central(&mut f, &start).await;
    let report = custody(&f, &start, false).await;
    *head.lock().unwrap() = Some("a".repeat(40));
    let attempt = start.binding.attempt_id;
    assert_eq!(
        dispose(&f, attempt, Uuid::new_v4(), report.operation_id)
            .await
            .0,
        409
    );
    assert!(held(&f, attempt).await);
    assert_eq!(
        head.lock().unwrap().as_deref(),
        Some("a".repeat(40).as_str())
    );
    peer.abort();
    peer.await.unwrap_err();
    assert_eq!(
        dispose(&f, attempt, Uuid::new_v4(), report.operation_id)
            .await
            .0,
        409
    );
    assert!(held(&f, attempt).await);
}

#[tokio::test]
async fn missing_stale_wrong_scope_and_superseded_local_reports_refuse() {
    let (mut f, start) = stopped_attempt().await;
    let attempt = start.binding.attempt_id;
    assert_eq!(
        dispose(&f, attempt, Uuid::new_v4(), Uuid::new_v4()).await.0,
        409
    );
    let absent = custody(&f, &start, false).await;
    let mut wrong = absent.clone();
    wrong.operation_id = Uuid::new_v4();
    wrong.stop_receipt_digest = "b".repeat(64);
    assert!(
        record_custody(&f.state, &context(&f).await, &wrong)
            .await
            .is_err()
    );
    wrong = absent.clone();
    wrong.binding.assignment_generation += 1;
    assert!(
        record_custody(&f.state, &context(&f).await, &wrong)
            .await
            .is_err()
    );
    wrong = absent.clone();
    wrong.boot_id = Uuid::new_v4();
    assert!(
        record_custody(&f.state, &context(&f).await, &wrong)
            .await
            .is_err()
    );
    custody(&f, &start, true).await;
    let mut delayed = absent.clone();
    delayed.operation_id = Uuid::new_v4();
    assert!(
        record_custody(&f.state, &context(&f).await, &delayed)
            .await
            .is_err()
    );
    assert_eq!(
        dispose(&f, attempt, Uuid::new_v4(), absent.operation_id)
            .await
            .0,
        409
    );
    let absent = custody(&f, &start, false).await;
    f.state.clock = Arc::new(|| {
        chrono::DateTime::from_timestamp_millis(common::profiled::NOW as i64 + 120000).unwrap()
    });
    assert_eq!(
        dispose(&f, attempt, Uuid::new_v4(), absent.operation_id)
            .await
            .0,
        409
    );
    assert!(held(&f, attempt).await);
}

#[tokio::test]
async fn staged_or_retained_transfers_prevent_source_loss_disposition() {
    for transfer_state in ["uploading", "import_pending", "retained", "rejected"] {
        let (f, start) = stopped_attempt().await;
        let report = custody(&f, &start, false).await;
        let pool = f.db.pool().await;
        let transfer = Uuid::new_v4();
        sqlx::query("INSERT INTO source_transfers(transfer_id,attempt_id,node_id,repository_id,artifact_id,import_operation_id,manifest,state) VALUES($1,$2,$3,$4,$5,$6,'{}',$7)")
            .bind(transfer).bind(start.binding.attempt_id).bind(f.node.node_id)
            .bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(transfer_state)
            .execute(&pool).await.unwrap();
        assert_eq!(
            dispose(
                &f,
                start.binding.attempt_id,
                Uuid::new_v4(),
                report.operation_id
            )
            .await
            .0,
            409,
            "{transfer_state}"
        );
        assert!(held(&f, start.binding.attempt_id).await);
        let retained: String =
            sqlx::query_scalar("SELECT state FROM source_transfers WHERE transfer_id=$1")
                .bind(transfer)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            retained, transfer_state,
            "recovery material must stay untouched"
        );
        assert_eq!(state(&f, &start).await["effects"]["kind"], "quiescent");
    }
}

#[tokio::test]
async fn unreconciled_effects_refuse_even_when_source_is_absent() {
    let (mut f, start) = stopped_attempt().await;
    let (_dir, _head, peer) = central(&mut f, &start).await;
    let report = custody(&f, &start, false).await;
    let pool = f.db.pool().await;
    // Synthetic historical binding for the malformed ledger row's real FK owner.
    sqlx::query("INSERT INTO agent_launch_bindings(attempt_id,node_id,binding,profile,context) VALUES($1,$2,'{}','{}','{}')")
        .bind(start.binding.attempt_id).bind(f.node.node_id).execute(&pool).await.unwrap();
    // A malformed/unknown row cannot be silently omitted or declared reconciled.
    sqlx::query("INSERT INTO agent_graph_operations(operation_id,attempt_id,node_id,request,payload_digest,mapped,policy,status,phase,created_at_ms,retained_bytes) VALUES($1,$2,$3,'{}',$4,'{}','{}','{}','unknown',1,2)")
        .bind(Uuid::new_v4()).bind(start.binding.attempt_id).bind(f.node.node_id).bind("a".repeat(64))
        .execute(&pool).await.unwrap();
    assert_eq!(
        dispose(
            &f,
            start.binding.attempt_id,
            Uuid::new_v4(),
            report.operation_id
        )
        .await
        .0,
        409
    );
    assert!(held(&f, start.binding.attempt_id).await);
    assert_eq!(state(&f, &start).await["effects"]["kind"], "unknown");
    peer.abort();
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn guarded_command_scopes_supervisors_to_the_original_project() {
    let (mut f, start) = stopped_attempt().await;
    let (_dir, _head, peer) = central(&mut f, &start).await;
    let report = custody(&f, &start, false).await;
    let pool = f.db.pool().await;
    let owner = aq_server::build_admin_router(f.state.clone());
    let machine = aq_server::build_worker_router_with_owner_app(f.state.clone(), owner);
    let params = json!({"attempt_id":start.binding.attempt_id,"operation_id":Uuid::new_v4(),
        "custody_operation_id":report.operation_id,"reason":"source absence verified"});
    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
        SELECT $1,1,jsonb_set(binding,'{project_id}',to_jsonb($1::text)),validated_at_ms,binding_observation
        FROM project_execution_bindings WHERE project_id=$2")
        .bind(other).bind(f.selection.lineage.project_id).execute(&pool).await.unwrap();
    let foreign = common::supervisor::supervisor_token(&f.state, &pool, Some(other)).await;
    let (status, body) = common::supervisor::supervised(
        &machine,
        &foreign,
        "attempt.dispose_source_loss",
        params.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let own =
        common::supervisor::supervisor_token(&f.state, &pool, Some(f.selection.lineage.project_id))
            .await;
    let (status, body) =
        common::supervisor::supervised(&machine, &own, "attempt.dispose_source_loss", params).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!held(&f, start.binding.attempt_id).await);
    peer.abort();
}
