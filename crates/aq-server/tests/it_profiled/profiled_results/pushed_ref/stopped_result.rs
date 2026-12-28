//! Task 7d3c1e52: a stopped attempt whose result names no pending effect is
//! settled by the server from its own operation ledger and aq-git custody
//! (`profiled_execution::stopped_settlement`). Before, effects stayed `unknown`
//! and recovery waited on a worker effects receipt that no worker route takes.
use super::*;
use aq_server::profiled_execution::stopped_settlement::{self, EFFECTS_RECONCILED, Settlement};
use std::sync::atomic::Ordering;

/// A stopped, Git-granted attempt that reported a result claiming changes and
/// naming no pending effect, and whose task branch was granted at `lease`.
async fn reported(lease: Option<&str>) -> (Fixture, TaskRef, ResultReport) {
    reported_as(
        lease,
        "Outcome: done; Changes: src/lib.rs; Copied: none; Codex exit 0; Result: completed checks",
    )
    .await
}

/// As [`reported`], with the result's own conclusion (which says whether it
/// changed anything).
async fn reported_as(lease: Option<&str>, conclusion: &str) -> (Fixture, TaskRef, ResultReport) {
    let (mut f, _, mut report) = prepare(true, true).await;
    report.conclusion = aq_admission::Label::new(conclusion).unwrap();
    assert!(report.pending_effect_ids.is_empty());
    let served = task_ref(&mut f, &mut report).await;
    let pool = f.db.pool().await;
    sqlx::query("UPDATE delivery_git_grants SET lease=$2 WHERE attempt_id=$1")
        .bind(report.binding.attempt_id)
        .bind(lease)
        .execute(&pool)
        .await
        .unwrap();
    results::record(&f.state, &context(&f).await, &report)
        .await
        .unwrap();
    (f, served, report)
}

async fn show(f: &Fixture, attempt: Uuid) -> Value {
    let mut conn = f.db.pool().await.acquire().await.unwrap();
    let now = f.time.load(Ordering::SeqCst) as u64;
    aq_profiled_state::replacement_sql::inspect(&mut conn, attempt, now)
        .await
        .unwrap()
        .unwrap()
}

/// The attempt's own replacement blockers. This fixture records no offer clock,
/// so `lineage_history_unknown` is always there and not this owner's fact.
fn blockers(view: &Value) -> Vec<String> {
    let all: Vec<String> = serde_json::from_value(view["replacement"]["blockers"].clone()).unwrap();
    all.into_iter()
        .filter(|b| b != "lineage_history_unknown")
        .collect()
}

/// The Setting's default.
const REPORT_OVERDUE_MS: u64 = aq_server::stall::settings::DEFAULT_REPORT_OVERDUE_SECS * 1000;

/// The worker's report is overdue (no fresh slot report frees it sooner).
fn overdue(f: &Fixture) {
    f.time
        .fetch_add(REPORT_OVERDUE_MS as i64 + 1, Ordering::SeqCst);
}

#[tokio::test]
async fn a_stopped_result_with_a_moved_task_branch_is_settled_without_a_worker_receipt() {
    let (f, served, report) = reported(None).await;
    let attempt = report.binding.attempt_id;
    let before = show(&f, attempt).await;
    assert_eq!(before["effects"]["kind"], "unknown", "{before}");
    assert!(
        blockers(&before).contains(&"effects_unknown".to_owned()),
        "{before}"
    );
    // Task d1f7587e: the result came before the slot release. Effects are
    // recorded now; source waits, since the worker may still push.
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Partial
    );
    let held = show(&f, attempt).await;
    assert_eq!(held["effects"]["kind"], "quiescent", "{held}");
    assert_eq!(held["retention"]["kind"], "pending", "{held}");
    let receipt = held["effects"]["receipt"].clone();
    let early = &held["stopped_settlement"];
    assert_eq!(early["trigger"], "stop_recorded", "{held}");
    assert_eq!(early["source_disposition"], "worker_source_pending");
    assert_eq!(
        early["evidence"]["source"]["blocker"], "stopped_source_recovery_required",
        "a reported result is not owed again"
    );
    // With effects recorded and the slot held, a further pass is not due.
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::NotDue("slot_still_held")
    );
    let head = "5".repeat(40);
    *served.at.lock().unwrap() = Some(head.clone());
    overdue(&f);
    let progress = stopped_settlement::Sweep::default()
        .tick(&f.state)
        .await
        .unwrap();
    assert_eq!(
        (progress.inspected, progress.closed),
        (1, 1),
        "{progress:?}"
    );
    let view = show(&f, attempt).await;
    assert_eq!(view["effects"]["kind"], "quiescent", "{view}");
    assert!(
        view["effects"]["receipt"]["id"]
            .as_str()
            .unwrap()
            .starts_with(EFFECTS_RECONCILED),
        "{view}"
    );
    assert_eq!(view["effects"]["receipt"], receipt, "{view}");
    assert_eq!(view["retention"]["kind"], "retained", "{view}");
    assert_eq!(blockers(&view), Vec::<String>::new(), "{view}");
    let settled = &view["stopped_settlement"];
    assert_eq!(settled["trigger"], "report_overdue", "{view}");
    // The row is recorded with its new trigger, never before the overdue time.
    let cited = settled["evidence"]["trigger_at_ms"].as_u64().unwrap();
    assert_eq!(
        json!(cited - REPORT_OVERDUE_MS),
        settled["evidence"]["stopped_at_ms"]
    );
    assert!(
        settled["recorded_at_ms"].as_u64().unwrap() >= cited,
        "{view}"
    );
    assert_eq!(settled["effects_disposition"], "reconciled", "{view}");
    assert_eq!(
        settled["source_disposition"], "task_branch_pushed",
        "{view}"
    );
    assert_eq!(settled["evidence"]["source"]["head"], head, "{view}");
    assert_eq!(
        settled["evidence"]["result"]["report_id"],
        json!(report.report_id)
    );
    assert_eq!(
        settled["evidence"]["result"]["pending_effect_ids"],
        json!([])
    );
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Unchanged
    );
}

#[tokio::test]
async fn a_missing_task_branch_is_a_typed_hold_owned_by_the_server() {
    let lease = "6".repeat(40);
    let (f, served, report) = reported(Some(&lease)).await;
    let attempt = report.binding.attempt_id;
    // aq-git no longer has the task branch, and nothing records its head as published.
    *served.at.lock().unwrap() = None;
    overdue(&f);
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Partial
    );
    let view = show(&f, attempt).await;
    assert_eq!(view["effects"]["kind"], "quiescent", "{view}");
    assert_ne!(view["retention"]["kind"], "retained", "{view}");
    assert_eq!(
        blockers(&view),
        vec!["source_not_retained".to_owned()],
        "{view}"
    );
    let settled = &view["stopped_settlement"];
    assert_eq!(
        settled["source_disposition"], "task_branch_missing",
        "{view}"
    );
    assert_eq!(
        settled["evidence"]["source"]["owner"], "aq_server",
        "{view}"
    );
    assert_eq!(settled["evidence"]["source"]["lease"], lease, "{view}");
    // The recovery for the missing source names the server, never the worker.
    let advice =
        aq_human_work::recovery::notice::action("replacement_source_retention_unknown", false)
            .unwrap();
    assert_eq!(advice.owner, "aq_server");
    // aq-git is read again on each pass: the restored branch settles it.
    let head = "7".repeat(40);
    *served.at.lock().unwrap() = Some(head.clone());
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Settled
    );
    let view = show(&f, attempt).await;
    assert_eq!(view["retention"]["kind"], "retained", "{view}");
    assert_eq!(
        view["stopped_settlement"]["source_disposition"],
        "task_branch_pushed"
    );
}

/// Supervisor clarification: a result head already merged into main is custody
/// even when the task branch is gone and the merged head is not the result head
/// (delivery renumbered a migration on top of it before the merge).
#[tokio::test]
async fn a_result_already_merged_into_main_is_custody_without_its_task_branch() {
    let lease = "6".repeat(40);
    let (f, served, report) = reported(Some(&lease)).await;
    let attempt = report.binding.attempt_id;
    let pool = f.db.pool().await;
    *served.at.lock().unwrap() = None;
    let (renumbered, merge) = ("8".repeat(40), "9".repeat(40));
    sqlx::query(
        "INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,attempt_id,result_id,
            pull_request,target,target_ref,expected_head_sha,merge_sha,observed_at_ms)
         VALUES($1,$2,$3,$4,$5,995,'{}','refs/heads/main',$6,$7,$8)",
    )
    .bind(Uuid::new_v4())
    .bind(f.selection.lineage.project_id)
    .bind(f.selection.lineage.task_id)
    .bind(attempt)
    .bind(report.report_id)
    .bind(&renumbered)
    .bind(&merge)
    .bind(f.time.load(Ordering::SeqCst))
    .execute(&pool)
    .await
    .unwrap();
    overdue(&f);
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Settled
    );
    let view = show(&f, attempt).await;
    assert_eq!(view["retention"]["kind"], "retained", "{view}");
    assert_eq!(view["effects"]["kind"], "quiescent", "{view}");
    assert_eq!(blockers(&view), Vec::<String>::new(), "{view}");
    let settled = &view["stopped_settlement"];
    assert_eq!(settled["source_disposition"], "merged_to_main", "{view}");
    let published = &settled["evidence"]["source"]["published"];
    assert_eq!(published["evidence"], "merge", "{view}");
    assert_eq!(published["pull_request"], 995, "{view}");
    assert_eq!(published["merge_sha"], merge, "{view}");
}

/// The head of the task's open pull request is custody as well.
#[tokio::test]
async fn an_open_pull_request_at_the_task_branch_head_is_custody() {
    let lease = "6".repeat(40);
    let (f, served, report) = reported(Some(&lease)).await;
    let attempt = report.binding.attempt_id;
    // The branch did not move during this attempt; its head is the open PR's head.
    *served.at.lock().unwrap() = Some(lease.clone());
    sqlx::query(
        "INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,
            updated_at_ms,checks_head) VALUES($1,994,'https://example.invalid/pull/994','open',
            'mergeable','pending',1,$2)",
    )
    .bind(f.selection.lineage.task_id)
    .bind(&lease)
    .execute(&f.db.pool().await)
    .await
    .unwrap();
    overdue(&f);
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Settled
    );
    let settled = &show(&f, attempt).await["stopped_settlement"];
    assert_eq!(
        settled["source_disposition"], "open_pull_request",
        "{settled}"
    );
    assert_eq!(
        settled["evidence"]["source"]["published"]["pull_request"],
        994
    );
}

const UNCHANGED: &str =
    "Outcome: done; Changes: none; Copied: none; Codex exit 0; Result: nothing to change";

/// The task's `source_push_owed` hold, as the result's recording leaves it
/// when the pushed head is not (yet) in aq-git.
async fn hold_push_owed(f: &Fixture, attempt: Uuid) {
    let pool = f.db.pool().await;
    let mut tx = pool.begin().await.unwrap();
    let now = chrono::DateTime::from_timestamp_millis(f.time.load(Ordering::SeqCst)).unwrap();
    let lineage = &f.selection.lineage;
    assert!(
        aq_machine_control::holds::push_owed(
            &mut tx,
            (lineage.project_id, lineage.task_id, attempt),
            now
        )
        .await
        .unwrap()
    );
    tx.commit().await.unwrap();
}

/// `(cleared_by)` of each `source_push_owed` hold of the task, oldest first.
async fn push_owed_holds(f: &Fixture) -> Vec<Option<String>> {
    sqlx::query_scalar(
        "SELECT cleared_by FROM task_holds WHERE task_id=$1 AND reason='source_push_owed'
         ORDER BY held_at",
    )
    .bind(f.selection.lineage.task_id)
    .fetch_all(&f.db.pool().await)
    .await
    .unwrap()
}

/// The settlement row as `worker.hold_diagnosis` reads it for a freed slot
/// (`aq_manual_sessions::diagnostics::held_slot::freed`).
async fn diagnosed(f: &Fixture, attempt: Uuid) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('trigger',trigger,'effects_disposition',effects_disposition,
            'source_disposition',source_disposition,'evidence',evidence,
            'recorded_at_ms',recorded_at_ms,'updated_at_ms',updated_at_ms)
         FROM stopped_attempt_settlements WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&f.db.pool().await)
    .await
    .unwrap()
}

/// Settlement itself neither releases the attempt's claim on the task nor
/// abandons the attempt: `task.retry` replaces it (B4).
async fn claim_untouched(f: &Fixture, attempt: Uuid) {
    let pool = f.db.pool().await;
    let holds_task: bool =
        sqlx::query_scalar("SELECT holds_task FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(holds_task, "settlement released the claim");
    let (releases, abandoned): (i64, bool) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM profiled_replacement_releases WHERE attempt_id=$1),
                EXISTS(SELECT 1 FROM profiled_stopped_dispositions WHERE attempt_id=$1)",
    )
    .bind(attempt)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((releases, abandoned), (0, false));
}

/// The branch head equals the lease and no merge or pull request holds it.
/// A result that changed nothing leaves nothing to push: the branch is kept at
/// the lease (`result_unchanged`); it never owed a push.
#[tokio::test]
async fn an_unmoved_task_branch_of_an_unchanged_result_is_retained_as_result_unchanged() {
    let lease = "6".repeat(40);
    let (f, served, report) = reported_as(Some(&lease), UNCHANGED).await;
    let attempt = report.binding.attempt_id;
    *served.at.lock().unwrap() = Some(lease.clone());
    // An unchanged result owes no push, so the task has no `source_push_owed` hold.
    assert!(push_owed_holds(&f).await.is_empty());
    overdue(&f);
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Settled
    );
    let view = show(&f, attempt).await;
    assert_eq!(view["effects"]["kind"], "quiescent", "{view}");
    assert_eq!(view["retention"]["kind"], "retained", "{view}");
    assert_eq!(
        view["retention"]["receipt"]["id"],
        format!("aq.git-task-ref/{attempt}"),
        "{view}"
    );
    assert_eq!(blockers(&view), Vec::<String>::new(), "{view}");
    let settled = &view["stopped_settlement"];
    assert_eq!(settled["source_disposition"], "result_unchanged", "{view}");
    assert_eq!(settled["evidence"]["source"]["head"], lease, "{view}");
    assert_eq!(settled["evidence"]["source"]["changed"], false, "{view}");
    assert!(
        settled["evidence"]["source"]["owed_push_given_up"].is_null(),
        "{view}"
    );
    assert!(push_owed_holds(&f).await.is_empty());
    let diagnosis = diagnosed(&f, attempt).await;
    assert_eq!(diagnosis["source_disposition"], "result_unchanged");
    assert_eq!(diagnosis["evidence"], settled["evidence"]);
    claim_untouched(&f, attempt).await;
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Unchanged
    );
}

/// The same unmoved branch, but the result reports changes: nothing reached
/// the branch before the slot was freed, so the unpushed work is given up, the
/// branch is retained where the lease left it and the owed push ends.
#[tokio::test]
async fn an_unmoved_task_branch_of_a_changed_result_gives_up_the_unpushed_work() {
    let lease = "6".repeat(40);
    let (f, served, report) = reported(Some(&lease)).await;
    let attempt = report.binding.attempt_id;
    *served.at.lock().unwrap() = Some(lease.clone());
    hold_push_owed(&f, attempt).await;
    assert_eq!(push_owed_holds(&f).await, vec![None]);
    overdue(&f);
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Settled
    );
    let view = show(&f, attempt).await;
    assert_eq!(view["effects"]["kind"], "quiescent", "{view}");
    assert_eq!(view["retention"]["kind"], "retained", "{view}");
    assert_eq!(
        view["retention"]["receipt"]["id"],
        format!("aq.git-task-ref/{attempt}"),
        "{view}"
    );
    assert_eq!(blockers(&view), Vec::<String>::new(), "{view}");
    let settled = &view["stopped_settlement"];
    assert_eq!(
        settled["source_disposition"], "unpushed_work_not_retained",
        "{view}"
    );
    let source = &settled["evidence"]["source"];
    assert_eq!(source["head"], lease, "{view}");
    assert_eq!(source["owed_push_given_up"], true, "{view}");
    assert_eq!(source["reason"], "no_checkpoint_before_slot_free", "{view}");
    assert_eq!(
        push_owed_holds(&f).await,
        vec![Some("ended".to_owned())],
        "settlement ends the owed push"
    );
    let diagnosis = diagnosed(&f, attempt).await;
    assert_eq!(
        diagnosis["source_disposition"],
        "unpushed_work_not_retained"
    );
    assert_eq!(diagnosis["evidence"], settled["evidence"]);
    claim_untouched(&f, attempt).await;
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Unchanged
    );
}

/// The retired worker receipt-inventory route answers 410 for any method, so an
/// older worker sees it is gone instead of an unmatched-route 404.
#[tokio::test]
async fn the_retired_receipt_inventory_route_answers_gone() {
    use aq_server::profiled_execution::reconciliation::{RETIRED_RECEIPT_INVENTORY, ROUTE_RETIRED};
    use tower::ServiceExt;
    let (f, _, _) = prepare(true, true).await;
    let worker = aq_server::build_worker_router(f.state.clone());
    for method in ["POST", "GET"] {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(RETIRED_RECEIPT_INVENTORY)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                "{\"contract\":\"receipt-inventory-v2\"}",
            ))
            .unwrap();
        let response = worker.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::GONE, "{method}");
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], ROUTE_RETIRED, "{body}");
    }
}

/// Re-adoption can lose the agent channel's commands and final claim. Reproduce
/// that server boundary: a verified stop, no result, no new slot report and no
/// worker effects submission. An intermediate pushed branch must not release
/// final local work while custody is still unconfirmed. The existing overdue
/// boundary remains available to a legacy worker that cannot confirm custody.
#[tokio::test]
async fn a_stop_with_lost_worker_commands_settles_when_recovery_pushes_its_source() {
    let (mut f, _, mut report) = prepare(true, true).await;
    let served = task_ref(&mut f, &mut report).await;
    let attempt = report.binding.attempt_id;
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Partial
    );
    let pending = show(&f, attempt).await;
    assert_eq!(pending["effects"]["kind"], "quiescent", "{pending}");
    assert_eq!(pending["retention"]["kind"], "pending", "{pending}");
    assert_eq!(
        pending["stopped_settlement"]["source_disposition"],
        "worker_source_pending"
    );
    assert_eq!(
        pending["stopped_settlement"]["evidence"]["source"]["next_action"]["command"],
        "aq-worker reconcile-native"
    );
    let head = "8".repeat(40);
    *served.at.lock().unwrap() = Some(head.clone());
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Unchanged
    );
    let protected = show(&f, attempt).await;
    assert_eq!(protected["retention"]["kind"], "pending", "{protected}");
    assert_eq!(
        protected["stopped_settlement"]["source_disposition"],
        "worker_source_pending"
    );
    overdue(&f);
    let progress = stopped_settlement::Sweep::default()
        .tick(&f.state)
        .await
        .unwrap();
    assert_eq!(
        (progress.inspected, progress.closed, progress.refused),
        (1, 1, 0)
    );
    let settled = show(&f, attempt).await;
    assert_eq!(settled["effects"]["kind"], "quiescent", "{settled}");
    assert_eq!(settled["retention"]["kind"], "retained", "{settled}");
    assert_eq!(settled["stopped_settlement"]["trigger"], "report_overdue");
    assert_eq!(
        settled["stopped_settlement"]["evidence"]["source"]["head"],
        head
    );
    let reports: i64 =
        sqlx::query_scalar("SELECT count(*) FROM profiled_result_reports WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&f.db.pool().await)
            .await
            .unwrap();
    assert_eq!(
        reports, 0,
        "settlement must not fabricate a result or final message"
    );
}

#[tokio::test]
async fn database_busy_terminal_ingress_does_not_prevent_stopped_settlement() {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let (mut f, _, mut report) = prepare(true, true).await;
    let served = task_ref(&mut f, &mut report).await;
    let attempt = report.binding.attempt_id;
    let pool = f.state.store.terminal_upload_pool_for_testing();
    let mut held = Vec::new();
    for _ in 0..pool.options().get_max_connections() {
        held.push(pool.acquire().await.unwrap());
    }
    let peer = json!({"kind":"remote", "node_id":report.identity.node_id,"boot_id":report.identity.boot_id});
    let aq_admission::SessionIdentity::Remote { session_id, .. } = report.binding.session else {
        unreachable!()
    };
    let body = json!({"version":1,"capability":"terminal-relay-v1","exchange_id":Uuid::new_v4(),"cursor":0,
        "peer":peer,"receipts":[],"epoch_receipts":[],"resize_receipts":[],"fence_acks":[],"frames":[],"snapshots":[],
        "gaps":[{"terminal":{"terminal_id":Uuid::new_v4(),"epoch":1,
            "session":{"kind":"remote","node_id":report.identity.node_id,"boot_id":report.identity.boot_id,
                "attempt_id":attempt,"session_id":session_id,"assignment_generation":report.binding.assignment_generation}},
            "first_missing":1,"last_missing":1}]});
    let response = aq_server::build_worker_router(f.state.clone())
        .oneshot(
            Request::post("/v1/terminal-relay/upload")
                .header("authorization", format!("Bearer {}", f.credential))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        f.state
            .store
            .admission_for_testing()
            .terminal_upload_refusals()["database_busy"],
        1
    );
    drop(held);
    // The live boot has not freed its slot or confirmed terminal custody.
    // Reconcile effects now; the legacy overdue boundary later settles source.
    *served.at.lock().unwrap() = Some("9".repeat(40));
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Partial
    );
    assert_eq!(show(&f, attempt).await["effects"]["kind"], "quiescent");
    assert_eq!(show(&f, attempt).await["retention"]["kind"], "pending");
    overdue(&f);
    let progress = stopped_settlement::Sweep::default()
        .tick(&f.state)
        .await
        .unwrap();
    assert_eq!(
        (progress.inspected, progress.closed, progress.refused),
        (1, 1, 0)
    );
    let settled = show(&f, attempt).await;
    assert_eq!(settled["effects"]["kind"], "quiescent", "{settled}");
    assert_eq!(settled["retention"]["kind"], "retained", "{settled}");
    assert_eq!(settled["stopped_settlement"]["trigger"], "report_overdue");
}

/// A sweep cancelled during aq-git I/O must leave durable ledger progress and
/// a visible source blocker. Use an I/O barrier, not an eight-second sleep.
#[tokio::test]
async fn cancelling_a_central_source_read_keeps_effects_reconciled_and_retries() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let (mut f, _, mut report) = prepare(true, true).await;
    let _served = task_ref(&mut f, &mut report).await;
    let attempt = report.binding.attempt_id;
    overdue(&f);
    let socket = &f.state.source_retention.as_ref().unwrap().config.git_socket;
    std::fs::remove_file(socket).unwrap();
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    let state = f.state.clone();
    let mut pending =
        tokio::spawn(async move { stopped_settlement::settle(&state, attempt).await });
    let (blocked, _) = tokio::select! {
        accepted = listener.accept() => accepted.unwrap(),
        outcome = &mut pending => panic!("expected central source inspection, got {outcome:?}"),
    };
    let during = show(&f, attempt).await;
    assert_eq!(during["effects"]["kind"], "quiescent", "{during}");
    assert_eq!(during["retention"]["kind"], "pending", "{during}");
    assert_eq!(
        during["stopped_settlement"]["source_disposition"],
        "task_branch_read_pending"
    );
    assert_eq!(
        during["stopped_settlement"]["evidence"]["source"]["blocker"],
        "stopped_source_inspection_pending"
    );
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    drop(blocked);
    // A restarted/disposable cursor retries the same source read. The ledger
    // evidence from the committed first pass survives the second pass too.
    let answer = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = tokio::io::BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["operation"], "ref.show");
        let reply = json!({"protocol_version":1,"request_id":request["request_id"],"ok":true,
            "result":{"ref":request["params"]["ref"],"oid":{"algorithm":"sha1","hex":"7".repeat(40)}}});
        reader
            .get_mut()
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .unwrap();
    };
    let mut sweep = stopped_settlement::Sweep::default();
    let (progress, ()) = tokio::join!(sweep.tick(&f.state), answer);
    let progress = progress.unwrap();
    assert_eq!(
        (progress.inspected, progress.closed, progress.refused),
        (1, 1, 0)
    );
    let settled = show(&f, attempt).await;
    assert_eq!(settled["effects"]["kind"], "quiescent", "{settled}");
    assert_eq!(settled["retention"]["kind"], "retained", "{settled}");
    assert_eq!(
        settled["stopped_settlement"]["evidence"]["effects"]["graph_operations"],
        0
    );
}

/// The attempt's recovery reason as the task read shows it.
async fn recovery_wait(f: &Fixture, attempt: Uuid) -> Option<Value> {
    let pool = f.db.pool().await;
    let state: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&pool)
            .await
            .unwrap();
    let hold = aq_human_work::Hold::from_authority(attempt, &state);
    aq_human_work::attempt_recovery_wait(&pool, &hold).await
}

/// Live 2026-12-25 (after central aq-git was replaced): a stopped attempt's
/// worker resent its result every 5 s and got 503 `maintenance`, because aq-git
/// refused `ref.show` for the attempt's binding; the stopped-attempt sweep read
/// the same branch and recorded `task_branch_unread` on every pass, while the
/// task waited in `stopped_result_recovery_pending` for the slot the worker
/// kept. Now the refusal is typed, the sweep records `source_not_found` after
/// its bound, the late result is refused finally so the worker frees the slot,
/// and a branch aq-git shows again is still retained.
#[tokio::test]
async fn an_unconfirmable_pushed_result_and_its_stopped_settlement_end_within_the_bound() {
    use aq_delivery::git_grant::{Pushed, PushedRef};
    let (mut f, _, mut report) = prepare(true, true).await;
    report.conclusion = aq_admission::Label::new(
        "Outcome: done; Changes: src/lib.rs; Copied: none; Codex exit 0; Result: completed checks",
    )
    .unwrap();
    let served = task_ref(&mut f, &mut report).await;
    let attempt = report.binding.attempt_id;
    let auth = context(&f).await;
    let pool = f.db.pool().await;
    let head = "4".repeat(40);
    let pushed = headers(&Pushed::At(PushedRef {
        reference: served.task_ref.clone(),
        head: head.clone(),
    }));
    let submit = || results::record_pushed(&f.state, &auth, &report, &pushed);
    let recorded = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM profiled_result_reports WHERE attempt_id=$1",
            )
            .bind(attempt)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };

    // A transient aq-git failure and a definitive refusal are both retryable
    // 503s, each under its own cause, never `maintenance`.
    for (error, cause) in [
        (
            json!({"code":"state_busy","message":"busy","retry":"safe_same_operation"}),
            "aq_git_unavailable",
        ),
        (
            json!({"code":"binding_generation_mismatch","message":"stale","retry":"never"}),
            "aq_git_refused",
        ),
    ] {
        *served.error.lock().unwrap() = Some(error);
        let refused = submit().await.unwrap_err();
        assert_eq!(refused.status().as_u16(), 503, "{refused:?}");
        assert_eq!(refused.to_api_error().error, cause);
    }
    assert_eq!(recorded().await, 0);
    let wait = recovery_wait(&f, attempt).await.unwrap();
    assert_eq!(wait["code"], "stopped_result_recovery_pending");
    assert_eq!(wait["wake_condition"], "stopped_result_reconciled");

    // The sweep reconciles effects at once and reads the branch once the
    // report is overdue: aq-git still refuses, so the branch is unread.
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Partial
    );
    overdue(&f);
    let unread_at = f.time.load(Ordering::SeqCst) as u64;
    stopped_settlement::settle(&f.state, attempt).await.unwrap();
    let unread = show(&f, attempt).await;
    let settled = &unread["stopped_settlement"];
    assert_eq!(
        settled["source_disposition"], "task_branch_unread",
        "{unread}"
    );
    assert_eq!(settled["evidence"]["source"]["reason"], "aq_git_refused");
    assert_eq!(
        settled["evidence"]["source"]["unverified_since_ms"],
        json!(unread_at)
    );
    // Within the bound, the same report is still a retryable 503.
    assert_eq!(submit().await.unwrap_err().status().as_u16(), 503);
    f.time.fetch_add(
        stopped_settlement::SOURCE_VERIFY_LIMIT_MS as i64 - 1,
        Ordering::SeqCst,
    );
    stopped_settlement::settle(&f.state, attempt).await.unwrap();
    assert_eq!(
        show(&f, attempt).await["stopped_settlement"]["source_disposition"],
        "task_branch_unread"
    );

    // At the bound: the typed outcome, owned by the project supervisor;
    // nothing is retained and no result is fabricated.
    f.time.fetch_add(1, Ordering::SeqCst);
    stopped_settlement::settle(&f.state, attempt).await.unwrap();
    let view = show(&f, attempt).await;
    let settled = &view["stopped_settlement"];
    assert_eq!(settled["source_disposition"], "source_not_found", "{view}");
    assert_eq!(
        settled["evidence"]["source"]["reason"],
        "task_branch_unread"
    );
    assert_eq!(
        settled["evidence"]["source"]["read_failure"],
        "aq_git_refused"
    );
    assert_eq!(settled["evidence"]["source"]["owner"], "project_supervisor");
    assert_eq!(
        settled["evidence"]["source"]["unverified_since_ms"],
        json!(unread_at)
    );
    assert_eq!(view["effects"]["kind"], "quiescent", "{view}");
    assert_eq!(view["retention"]["kind"], "pending", "{view}");
    // Another pass keeps the outcome (its time is not reset).
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Unchanged
    );
    assert_eq!(show(&f, attempt).await["stopped_settlement"], *settled);

    // The task leaves stopped_result_recovery_pending for the typed outcome.
    let wait = recovery_wait(&f, attempt).await.unwrap();
    assert_eq!(wait["code"], "stopped_source_not_found", "{wait}");
    assert_eq!(wait["blocker_owner"], "project_supervisor");

    // The late result is now refused finally, with the text the worker reads
    // as final (it archives the attempt and frees its slot); nothing recorded.
    let refused = submit().await.unwrap_err();
    assert_eq!(refused.status().as_u16(), 409, "{refused:?}");
    let body = refused.to_api_error();
    assert_eq!(body.error, "result_source_not_found");
    assert!(body.message.starts_with("execution cancelled"), "{body:?}");
    assert_eq!(recorded().await, 0);
    claim_untouched(&f, attempt).await;

    // aq-git is still read on each pass: a branch it shows again is retained.
    *served.error.lock().unwrap() = None;
    *served.at.lock().unwrap() = Some(head.clone());
    assert_eq!(
        stopped_settlement::settle(&f.state, attempt).await.unwrap(),
        Settlement::Settled
    );
    let found = show(&f, attempt).await;
    assert_eq!(found["retention"]["kind"], "retained", "{found}");
    assert_eq!(
        found["stopped_settlement"]["source_disposition"],
        "task_branch_pushed"
    );
    assert_eq!(
        found["stopped_settlement"]["evidence"]["source"]["head"],
        head
    );
    // Settled, the claim only waits for a worker poll to replace the attempt.
    let wait = recovery_wait(&f, attempt).await.unwrap();
    assert_eq!(wait["code"], "stopped_result_recovery_pending");
    assert_eq!(wait["wake_condition"], "worker_poll");
}
