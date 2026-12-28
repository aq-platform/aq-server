//! Task 8852b35b (aq-worker task 01677484): the pull request merged at the
//! retained head and `result.delivery.merged` recorded it, but settlement
//! stayed pending. The lineage had spent its retry and return budget, and its
//! finished attempt still held the task (`attempt_stopped_not_released`). The
//! only way out was `attempt.abandon` followed by `task.complete`.
//!
//! A verified merge of the exact result is its delivery. It needs no further
//! attempt or return, so the budget holds that only gate those never gate its
//! settlement: the merge settles the result, releases the claim and completes
//! the task once.
use super::*;
use aq_server::playbooks::{
    domain::delivery_decisions::{self as decisions},
    host_adapters::ServerSettlement,
};

/// The budget holds the scheduler records for a lineage that may start no
/// further attempt, and that only the owner could otherwise end.
const EXHAUSTED: [&str; 3] = [
    "returns_exhausted",
    "lineage_retry_budget_exhausted",
    "replacement_policy_retry_budget_exhausted",
];

/// Delivery spent its returns on the result and held it, and the scheduler
/// recorded `hold` for the attempt that still holds the task.
async fn exhaust(c: &Case, hold: &str) {
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,detail,decided_at_ms) VALUES($1,$2,'held','returns_exhausted','failed check \"tests\"',$3)")
        .bind(c.id.report_id).bind(c.id.task_id).bind(NOW as i64 - 60_000)
        .execute(&c.pool).await.unwrap();
    sqlx::query("INSERT INTO delivery_tasks(task_id,returns) VALUES($1,2) ON CONFLICT(task_id) DO UPDATE SET returns=2")
        .bind(c.id.task_id).execute(&c.pool).await.unwrap();
    sqlx::query("INSERT INTO task_holds(comment_id,project_id,task_id,attempt_id,attempts,reason,comment_body,held_at)
        VALUES($1,$2,$3,$4,1,$5,'retry budget exhausted',to_timestamp(1))")
        .bind(Uuid::new_v4()).bind(c.id.project_id).bind(c.id.task_id).bind(c.id.attempt_id).bind(hold)
        .execute(&c.pool).await.unwrap();
}

/// What a retry, a delivery return or an abandonment would have left behind.
#[derive(Debug, PartialEq)]
struct Lineage {
    attempts: i64,
    returns: i32,
    abandoned: i64,
    overrides: i64,
    fresh_starts: i64,
}
async fn lineage(c: &Case) -> Lineage {
    let (attempts, returns, abandoned, overrides, fresh_starts) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM execution_attempts WHERE task_id=$1),
                (SELECT COALESCE(max(returns),0) FROM delivery_tasks WHERE task_id=$1),
                (SELECT count(*) FROM profiled_stopped_dispositions x
                   JOIN execution_attempts a USING(attempt_id) WHERE a.task_id=$1),
                (SELECT count(*) FROM task_limit_overrides WHERE task_id=$1),
                (SELECT count(*) FROM task_fresh_starts WHERE task_id=$1)",
    )
    .bind(c.id.task_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    Lineage {
        attempts,
        returns,
        abandoned,
        overrides,
        fresh_starts,
    }
}

/// The task's gates after settlement: its open holds and its owner gate.
async fn gates(c: &Case) -> (Vec<String>, Option<String>) {
    let open = sqlx::query_scalar(
        "SELECT reason FROM task_holds WHERE task_id=$1 AND cleared_at IS NULL ORDER BY reason",
    )
    .bind(c.id.task_id)
    .fetch_all(&c.pool)
    .await
    .unwrap();
    let gate = sqlx::query_scalar("SELECT task_owner_hold_reason($1)")
        .bind(c.id.task_id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
    (open, gate)
}

/// The reported state: the attempt finished, its stop is proven, and it
/// still holds the task.
async fn assert_stopped_not_released(c: &Case) {
    let state: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(c.id.attempt_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    let hold = aq_human_work::Hold::from_authority(c.id.attempt_id, &state);
    assert_eq!(
        hold.reason().unwrap()["code"],
        "attempt_stopped_not_released",
        "{state}"
    );
    assert!(c.env.holds_task().await);
}

#[tokio::test]
async fn a_verified_merge_settles_a_stopped_attempt_whose_budget_is_exhausted() {
    for hold in EXHAUSTED {
        let (c, _service, _url, _reads) = Box::pin(setup_with_dequeue(false)).await;
        exhaust(&c, hold).await;
        assert_stopped_not_released(&c).await;
        let before = lineage(&c).await;
        assert_eq!(gates(&c).await.0, vec![hold.to_owned()]);

        let input = params(&c, Uuid::new_v4());
        let receipt = report(&c, input.clone()).await;
        assert_eq!(receipt["replay"]["state"], "completed", "{hold}: {receipt}");
        assert!(!c.env.holds_task().await, "{hold}: the claim is released");
        let decision: String =
            sqlx::query_scalar("SELECT decision FROM delivery_decisions WHERE result_id=$1")
                .bind(c.id.report_id)
                .fetch_one(&c.pool)
                .await
                .unwrap();
        assert_eq!(decision, "completed", "{hold}");
        assert_eq!(c.env.writes.load(Ordering::SeqCst), 1, "{hold}");
        check_graph_completion(&c.env);
        // Settled through the ordinary completion: no retry, no return, no
        // abandonment, no override and no relaunch of delivery.
        assert_eq!(lineage(&c).await, before, "{hold}");
        assert!(events(&c).await.is_empty(), "{hold}");
        assert_eq!(gates(&c).await, (vec![], None), "{hold}");
        let audit: Value = sqlx::query_scalar(
            "SELECT original_task_hold FROM delivery_merge_resolutions WHERE result_id=$1",
        )
        .bind(c.id.report_id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(audit["reason"], hold);

        // Replaying the same receipt answers it again and completes nothing more.
        assert_eq!(report(&c, input).await, receipt, "{hold}");
        assert_eq!(c.env.writes.load(Ordering::SeqCst), 1, "{hold}");
        assert_eq!(lineage(&c).await, before, "{hold}");
        let port = ServerSettlement(c.env.f.state.clone());
        let ids = (c.id.task_id, c.id.report_id);
        let again = decisions::settle_recorded_merge(&port, &c.pool, NOW as i64, ids);
        assert_eq!(again.await.unwrap().as_deref(), Some("completed"));
        assert_eq!(c.env.writes.load(Ordering::SeqCst), 1, "{hold}");
    }
}

/// The automatic path: delivery's own merge observation, found by
/// reconciliation, settles the same state.
#[tokio::test]
async fn reconciliation_settles_an_observed_merge_whose_budget_is_exhausted() {
    let c = Box::pin(Case::new()).await;
    exhaust(&c, "lineage_retry_budget_exhausted").await;
    assert_stopped_not_released(&c).await;
    let before = lineage(&c).await;
    sqlx::query("INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,attempt_id,result_id,pull_request,target,target_ref,expected_head_sha,merge_sha,observed_at_ms) VALUES($1,$2,$3,$4,$5,32,$6,'refs/heads/main',$7,$8,$9)")
        .bind(Uuid::new_v4()).bind(c.id.project_id).bind(c.id.task_id).bind(c.id.attempt_id)
        .bind(c.id.report_id).bind(serde_json::to_value(&c.target).unwrap())
        .bind(&c.id.head).bind("42c80caf".repeat(5)).bind(NOW as i64 - 1)
        .execute(&c.pool).await.unwrap();
    let port = ServerSettlement(c.env.f.state.clone());
    for expected in [vec![c.id.task_id], vec![]] {
        let settled = decisions::settle_recorded_merges(&port, &c.pool, NOW as i64, NOW as i64);
        assert_eq!(settled.await.unwrap(), expected);
    }
    assert!(!c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(lineage(&c).await, before);
    assert_eq!(gates(&c).await, (vec![], None));
}

/// A merge of another head proves nothing about the retained result: the
/// budget hold stays, and reconciliation reports the mismatch once.
#[tokio::test]
async fn a_merge_at_another_head_leaves_the_exhausted_hold_and_names_the_mismatch() {
    let c = Box::pin(Case::new()).await;
    exhaust(&c, "lineage_retry_budget_exhausted").await;
    let before = lineage(&c).await;
    let other = "9".repeat(40);
    let forge = Forge {
        merged: c.task_pull(&other),
        alternate: None,
    };
    let delivery = Delivery::new(Arc::new(NoGit), Arc::new(forge));
    let Verdict::Merged(merged) = merge::task_branch_merge(&delivery, &c.target, &c.id)
        .await
        .unwrap()
    else {
        panic!("expected legacy task-branch evidence")
    };
    c.record(Uuid::new_v4(), &merged).await.unwrap();
    let port = ServerSettlement(c.env.f.state.clone());
    let ids = (c.id.task_id, c.id.report_id);
    let direct = decisions::settle_recorded_merge(&port, &c.pool, NOW as i64, ids);
    assert_eq!(direct.await.unwrap(), None);
    for _ in 0..2 {
        let settled = decisions::settle_recorded_merges(&port, &c.pool, NOW as i64, NOW as i64);
        assert!(settled.await.unwrap().is_empty());
    }
    assert!(c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 0);
    assert_eq!(lineage(&c).await, before);
    assert_eq!(
        gates(&c).await.0,
        vec!["lineage_retry_budget_exhausted".to_owned()]
    );
    let findings: Vec<String> = sqlx::query_scalar(
        "SELECT m.body FROM delivery_notifications n JOIN mailbox_messages m USING(message_id)
         WHERE n.project_id=$1 AND n.identity_digest=$2",
    )
    .bind(c.id.project_id)
    .bind(decisions::notify_key(&format!("verified_merge_unsettled/{}", c.id.report_id)).unwrap())
    .fetch_all(&c.pool)
    .await
    .unwrap();
    assert_eq!(findings.len(), 1, "{findings:?}");
    for named in [c.id.head.as_str(), other.as_str(), "does not match"] {
        assert!(findings[0].contains(named), "{}", findings[0]);
    }
}
