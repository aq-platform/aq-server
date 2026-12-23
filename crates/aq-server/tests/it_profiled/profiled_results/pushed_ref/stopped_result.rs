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

/// The worker's report is overdue (no fresh slot report frees it sooner).
fn overdue(f: &Fixture) {
    f.time.fetch_add(
        stopped_settlement::REPORT_OVERDUE_MS as i64 + 1,
        Ordering::SeqCst,
    );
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
    // While the slot may still be held, the worker may still push.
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
    assert_eq!(view["retention"]["kind"], "retained", "{view}");
    assert_eq!(blockers(&view), Vec::<String>::new(), "{view}");
    let settled = &view["stopped_settlement"];
    assert_eq!(settled["trigger"], "report_overdue", "{view}");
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
