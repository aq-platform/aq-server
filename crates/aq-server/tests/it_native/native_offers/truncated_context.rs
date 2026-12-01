//! A task with more blockers than its bounded Graph Context holds. Graph's
//! blocker aggregate (`GET .../readiness`), not the truncated Context, decides
//! whether the scheduler offers it; the truncation refuses the offer only when
//! that aggregate read fails.
use super::{holds::work, poll_offers};
use crate::common::native_offer::{Case, assembled, open_blocker, poll, poll_offered, setup};
use serde_json::json;
use std::sync::atomic::Ordering;

async fn attempts(c: &Case) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM execution_attempts")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}

/// Polls once more after any background assembly the first poll left running.
async fn poll_settled(c: &Case) -> serde_json::Value {
    let (status, body) = poll(c).await;
    assert!(status == 200 || status == 503, "{status} {body}");
    assembled(c).await;
    let (status, body) = poll(c).await;
    assert_eq!(status, 200, "{body}");
    assembled(c).await;
    body
}

#[tokio::test]
async fn a_task_whose_omitted_blockers_are_all_complete_is_ready_and_offered() {
    let c = setup().await;
    let task = c.env.lineage.task_id;
    c.mode.store(14, Ordering::SeqCst);
    let readiness = work(&c, task).await;
    assert_eq!(readiness["state"], "ready", "{readiness}");
    assert_eq!(readiness["complete"], true, "{readiness}");
    assert_eq!(
        readiness["blocker_counts"],
        json!({"total":"120","satisfied":"120","unsatisfied":"0"})
    );
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(poll_offers(&body).len(), 1, "{body}");
    assert_eq!(attempts(&c).await, 1);
}

#[tokio::test]
async fn one_open_blocker_among_the_omitted_ones_blocks_the_task_by_name() {
    let c = setup().await;
    let task = c.env.lineage.task_id;
    c.mode.store(15, Ordering::SeqCst);
    let body = poll_settled(&c).await;
    assert!(poll_offers(&body).is_empty(), "{body}");
    assert_eq!(attempts(&c).await, 0);
    let readiness = work(&c, task).await;
    assert_eq!(readiness["state"], "waiting", "{readiness}");
    assert_eq!(
        readiness["blocker_counts"],
        json!({"total":"121","satisfied":"120","unsatisfied":"1"})
    );
    let open: Vec<_> = (readiness["blockers"].as_array().unwrap().iter())
        .filter(|b| b["satisfied"] != true)
        .collect();
    assert_eq!(open.len(), 1, "{readiness}");
    assert_eq!(open[0]["id"], json!(open_blocker(task)));
    let codes: Vec<_> = (readiness["reasons"].as_array().unwrap().iter())
        .map(|r| r["code"].clone())
        .collect();
    assert!(!codes.contains(&json!("context_truncated")), "{readiness}");
}

#[tokio::test]
async fn a_failed_aggregate_read_falls_back_to_the_truncation() {
    let c = setup().await;
    let task = c.env.lineage.task_id;
    c.mode.store(16, Ordering::SeqCst);
    let body = poll_settled(&c).await;
    assert!(poll_offers(&body).is_empty(), "{body}");
    assert_eq!(attempts(&c).await, 0);
    let refusal: serde_json::Value =
        sqlx::query_scalar("SELECT refusal FROM task_offer_refusals WHERE task_id=$1")
            .bind(task)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(refusal["code"], "context_truncated");
    let readiness = work(&c, task).await;
    assert_eq!(readiness["state"], "unknown", "{readiness}");
    assert_eq!(readiness["reasons"][0]["code"], "context_truncated");
    // Once Graph answers the aggregate, the same task is offered.
    c.mode.store(14, Ordering::SeqCst);
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(poll_offers(&body).len(), 1, "{body}");
}
