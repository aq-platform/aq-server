//! Task be0615fc: a replacement whose predecessor's retained export handle no longer holds the
//! base commit (central aq-git was replaced) is never refused on every poll. AQ retains the
//! exact base again under a handle derived from the predecessor's export, verified by commit
//! id, fetching the predecessor's task branch from the remote when central aq-git lost the
//! commit too. A base that is in neither place is a typed refusal and then the owner hold
//! `replacement_retained_source_unrecoverable`, which `task.retry` with `fresh=true` releases
//! with an `unrecoverable_source` receipt.
use super::holds::{failed_once, held_reason, hold_rows, owner_actions, retry_with, work};
use crate::common::native_offer::{self, Case};
use aq_admission::control::{ControlReply, decode_reply};
use aq_machine_control::fresh::SOURCE_HOLD;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use uuid::Uuid;

/// The predecessor's linked export: its operation (the retention handle) and request.
async fn export_of(c: &Case, attempt: Uuid) -> (Uuid, aq_profiled_state::source_export::Request) {
    let (operation, bytes): (Uuid, Vec<u8>) = sqlx::query_as(
        "SELECT x.operation_id,e.request_bytes FROM profiled_launch_source_exports x
         JOIN profiled_source_exports e USING(operation_id) WHERE x.attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    (operation, serde_json::from_slice(&bytes).unwrap())
}

/// The attempt of the one offer a bounded number of polls returns (never an endless wait).
async fn offered_attempt(c: &Case) -> Uuid {
    for _ in 0..40 {
        let (status, body) = native_offer::poll(c).await;
        assert!(status == 200 || status == 503, "{body}");
        let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
        else {
            panic!("{body}")
        };
        if let Some(offer) = page.offers.first() {
            assert_eq!(page.offers.len(), 1, "{body}");
            return offer.offered.offer.binding.attempt_id;
        }
        native_offer::assembled(c).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("no offer after 40 polls");
}

async fn refused_poll(c: &Case) {
    let (status, body) = native_offer::poll(c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["body"]["offers"], json!([]), "{body}");
    native_offer::assembled(c).await;
}

async fn count(c: &Case, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(c.env.lineage.task_id)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}

/// The replacement's export: the predecessor's exact base, held by the recovered handle.
async fn assert_recovered(c: &Case, predecessor: Uuid, next: Uuid) {
    assert_ne!(next, predecessor);
    let (lost, request) = export_of(c, predecessor).await;
    let (operation, replacement) = export_of(c, next).await;
    assert_ne!(operation, lost, "a new export of the base");
    assert_eq!(replacement.base, request.base, "the exact base commit");
    assert_eq!(
        replacement.source_retention_handle,
        request.recovered_base_handle()
    );
    assert_ne!(replacement.source_retention_handle, lost);
    let again = c.source_loss.retained_again.lock().unwrap().clone();
    assert!(!again.is_empty(), "the base is retained again");
    for retained in &again {
        assert_eq!(retained["params"]["base"]["hex"], json!(request.base.hex));
        assert_eq!(
            retained["operation_id"],
            json!(request.recovered_base_handle())
        );
    }
    let task = c.env.lineage.task_id;
    assert_eq!(held_reason(&work(c, task).await), None);
    assert!(hold_rows(c, task).await.is_empty());
}

/// Criterion 1: central aq-git lost the predecessor's export handle but still has the commit.
/// The replacement retains the exact base again and is offered on the first poll.
#[tokio::test]
async fn a_replacement_whose_export_handle_was_lost_retains_its_base_again() {
    let (c, predecessor) = failed_once(None).await;
    let (lost, _) = export_of(&c, predecessor).await;
    c.source_loss.lost_handles.lock().unwrap().insert(lost);
    let next = offered_attempt(&c).await;
    assert_recovered(&c, predecessor, next).await;
    assert!(
        c.source_loss.task_ref_fetches.lock().unwrap().is_empty(),
        "the commit was still in central aq-git"
    );
    let refusals = "SELECT count(*) FROM task_offer_refusals WHERE task_id=$1";
    assert_eq!(count(&c, refusals).await, 0);
}

/// Criterion 1: central aq-git lost the handle and the commit; the predecessor's task branch on
/// the remote still has it. One fetch of that branch, then the same recovery.
#[tokio::test]
async fn a_replacement_whose_base_commit_was_lost_fetches_it_from_the_task_branch() {
    let (c, predecessor) = failed_once(None).await;
    let (lost, request) = export_of(&c, predecessor).await;
    let loss = &c.source_loss;
    loss.lost_handles.lock().unwrap().insert(lost);
    (loss.missing_commits.lock().unwrap()).insert(request.base.hex.clone());
    loss.remote_has_task_refs.store(true, Ordering::SeqCst);
    let next = offered_attempt(&c).await;
    assert_recovered(&c, predecessor, next).await;
    let fetches = loss.task_ref_fetches.lock().unwrap().clone();
    assert_eq!(fetches.len(), 1, "{fetches:?}");
    let branch = aq_delivery::commands::task_branch(c.env.lineage.task_id);
    assert_eq!(fetches[0]["params"]["ref"], json!(branch));
}

/// Criteria 2 and 3: the base is in neither central aq-git nor the remote. The poll records the
/// typed refusal naming the recovery command, the next poll holds the task for the owner (no
/// skip is counted, nothing starts), a plain retry is refused and the owner's fresh retry starts
/// one attempt from the current configured source with an `unrecoverable_source` receipt.
#[tokio::test]
async fn an_unrecoverable_base_is_held_for_an_owner_fresh_retry() {
    let (mut c, predecessor) = failed_once(None).await;
    let task = c.env.lineage.task_id;
    let (lost, request) = export_of(&c, predecessor).await;
    c.source_loss.lost_handles.lock().unwrap().insert(lost);
    let loss = c.source_loss.clone();
    let missing = &loss.missing_commits;
    missing.lock().unwrap().insert(request.base.hex.clone());

    refused_poll(&c).await;
    let refusal: Value =
        sqlx::query_scalar("SELECT refusal FROM task_offer_refusals WHERE task_id=$1")
            .bind(task)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(refusal["code"], "source_observation", "{refusal}");
    assert_eq!(
        refusal["reason"], "retained_source_unrecoverable",
        "{refusal}"
    );
    let fetches = c.source_loss.task_ref_fetches.lock().unwrap().len();
    assert_eq!(fetches, 1, "the remote was asked once");
    let readiness = work(&c, task).await;
    let shown = (readiness["reasons"].as_array().unwrap().iter())
        .find(|r| r["code"] == "source_observation")
        .cloned()
        .unwrap_or_else(|| panic!("{readiness}"));
    let message = shown["message"].as_str().unwrap();
    assert!(message.contains("task.retry with fresh=true"), "{shown}");

    // The next poll holds the task for the owner, recorded once; nothing starts.
    refused_poll(&c).await;
    let readiness = work(&c, task).await;
    assert_eq!(held_reason(&readiness).as_deref(), Some(SOURCE_HOLD));
    let held = (readiness["reasons"].as_array().unwrap().iter())
        .find(|r| r["code"] == "task_held")
        .cloned()
        .unwrap();
    assert_eq!(held["blocker_owner"], "project_owner", "{held}");
    assert_eq!(held["wake_condition"], "owner_retry_authorized", "{held}");
    assert!(
        held["message"].as_str().unwrap().contains("fresh=true"),
        "{held}"
    );
    refused_poll(&c).await;
    let rows = hold_rows(&c, task).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, SOURCE_HOLD);
    let skips = "SELECT count(*) FROM successor_skips WHERE task_id=$1";
    assert_eq!(count(&c, skips).await, 0, "not a counted skip loop");
    let attempts = "SELECT count(*) FROM execution_attempts WHERE task_id=$1";
    assert_eq!(count(&c, attempts).await, 1, "no attempt is spent");
    assert_eq!(c.source_loss.task_ref_fetches.lock().unwrap().len(), 1);
    assert!(c.source_loss.retained_again.lock().unwrap().is_empty());

    // A plain retry cannot release it; the owner's fresh retry does, with a typed receipt.
    owner_actions(&mut c).await;
    let (status, body) = retry_with(&c, Uuid::new_v4(), None, false).await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["code"], SOURCE_HOLD, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("fresh=true"),
        "{body}"
    );
    let (status, body) = retry_with(&c, Uuid::new_v4(), Some("base lost"), true).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    let receipts = body["data"]["receipt_refs"].as_array().unwrap();
    assert!(
        receipts
            .iter()
            .any(|r| r["type"] == "unrecoverable_source"
                && r["id"] == json!(predecessor.to_string())),
        "{body}"
    );
    let fresh = "SELECT count(*) FROM task_fresh_starts WHERE task_id=$1 AND hold_code='replacement_retained_source_unrecoverable'";
    assert!(count(&c, fresh).await > 0, "the fresh start is recorded");
    let refusals = "SELECT count(*) FROM task_offer_refusals WHERE task_id=$1";
    assert_eq!(count(&c, refusals).await, 0, "the refusal is cleared");

    // The current configured source is in central aq-git: one fresh attempt starts from it,
    // never from the lost base.
    missing.lock().unwrap().clear();
    let next = offered_attempt(&c).await;
    assert_ne!(next, predecessor);
    let (_, fresh_export) = export_of(&c, next).await;
    assert_ne!(fresh_export.source_retention_handle, lost);
    assert_ne!(
        fresh_export.source_retention_handle,
        request.recovered_base_handle()
    );
    assert!(c.source_loss.retained_again.lock().unwrap().is_empty());
    assert_eq!(held_reason(&work(&c, task).await), None);
    assert_eq!(count(&c, attempts).await, 2, "exactly one fresh attempt");
}

/// Criterion 4: a handle that still actively holds another commit is a changed or forged base.
/// It stays `retained_object_mismatch` and is never retained again.
#[tokio::test]
async fn a_handle_holding_another_commit_is_still_a_mismatch() {
    let (c, predecessor) = failed_once(None).await;
    let task = c.env.lineage.task_id;
    let (lost, request) = export_of(&c, predecessor).await;
    // The export handle is active and holds a different commit than the request's base.
    c.source_loss.changed_handles.lock().unwrap().insert(lost);
    refused_poll(&c).await;
    let refusal: Value =
        sqlx::query_scalar("SELECT refusal FROM task_offer_refusals WHERE task_id=$1")
            .bind(task)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(refusal["reason"], "retained_object_mismatch", "{refusal}");
    assert!(c.source_loss.retained_again.lock().unwrap().is_empty());
    let readiness = work(&c, task).await;
    assert_eq!(held_reason(&readiness), None);
    // Task b56041f3: the refusal names the exact commit, the handle that should hold it, the
    // handle AQ retains it again under and the task branch, and the recovery AQ supports; it
    // does not send the owner to a fresh start.
    let named = &refusal["retained_source"];
    assert_eq!(named["predecessor"], json!(predecessor), "{refusal}");
    assert_eq!(named["commit"], json!(request.base.hex), "{refusal}");
    assert_eq!(named["retention_handle"], json!(lost), "{refusal}");
    let again = request.recovered_base_handle();
    assert_eq!(named["recovery_handle"], json!(again), "{refusal}");
    let branch = aq_delivery::commands::task_branch(task);
    assert_eq!(named["task_ref"], json!(branch), "{refusal}");
    let shown = (readiness["reasons"].as_array().unwrap().iter())
        .find(|r| r["code"] == "source_observation")
        .cloned()
        .unwrap_or_else(|| panic!("{readiness}"));
    let message = shown["message"].as_str().unwrap();
    for exact in [
        &request.base.hex,
        &lost.to_string(),
        &again.to_string(),
        &branch,
    ] {
        assert!(message.contains(exact.as_str()), "{exact}: {shown}");
    }
    assert!(message.contains("no fresh=true retry is needed"), "{shown}");
}
