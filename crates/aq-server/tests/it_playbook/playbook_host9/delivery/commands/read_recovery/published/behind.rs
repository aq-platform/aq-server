//! Task a74ce96e: in a repository whose default branch has strict required
//! status checks and no merge queue (production: aq-worker, ruleset 27756133),
//! a published, open, non-draft pull request with every required check green
//! must be merged by delivery directly. A CLEAN one merges at once (aq-worker
//! PR #381). A BEHIND one (PR #386, head 228c6567) is updated from the base
//! first (GitHub's update-branch), its checks are awaited on the new head and
//! that head is merged: no merge is attempted on the stale head.
//!
//! Real here, as in the parent modules: the driver's quanta, the engine on
//! protected PostgreSQL, the host's delivery commands and the operation
//! runner. Synthetic: Graph, the result port, central Git and the forge
//! ([`super::Fake`]): no merge queue, and an update-branch that moves the head
//! to GitHub's merge commit of the result head `a…` and the base `b…`.
use super::*;
use aq_delivery::{ChecksState, Mergeability};

/// The forge's log lines that begin with `prefix`.
fn logged(r: &Recovery, prefix: &str) -> Vec<String> {
    let log = r.fake.log.lock().unwrap();
    log.iter()
        .filter(|l| l.starts_with(prefix))
        .cloned()
        .collect()
}

impl Recovery {
    /// Runs the driver, one GitHub poll interval per round, until `done`
    /// holds or `rounds` have passed; whether it held.
    async fn drive(&self, rounds: usize, done: impl Fn(&Self) -> bool) -> bool {
        let poll = aq_role_settings::delivery::DeliveryLimits::default().github_poll_interval_ms;
        for _ in 0..rounds {
            for _ in 0..10 {
                self.driver.quantum().await.unwrap();
            }
            if done(self) {
                return true;
            }
            self.h.later(poll as i64);
        }
        done(self)
    }
    /// Whether the original run returned `delivered`.
    async fn delivered(&self) -> bool {
        (self.runs().await.iter()).any(|run| run.outcome.as_deref() == Some("delivered"))
    }
    async fn diagnostics(&self) -> String {
        format!(
            "runs {:?}; await_checks {:?}; merge {:?}; log {:?}",
            self.runs().await,
            self.operations("pull_request.await_checks").await,
            self.operations("pull_request.merge").await,
            self.fake.log.lock().unwrap(),
        )
    }
}

/// Existing behaviour (aq-worker PR #381): CLEAN and green without a merge
/// queue, delivery merges the published head directly and settles the result.
#[tokio::test]
async fn a_clean_green_pull_request_without_a_merge_queue_is_merged_directly() {
    let r = opening().await;
    assert!(r.fake.queue.lock().unwrap().is_none());
    *r.fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    let merged = r.drive(20, |r| !logged(r, "merge ").is_empty()).await;
    assert!(merged, "{}", r.diagnostics().await);
    assert_eq!(logged(&r, "merge "), [format!("merge squash {}", oid('a'))]);
    assert!(logged(&r, "update-branch").is_empty());
    r.drive(10, |_| false).await;
    assert!(r.delivered().await, "{}", r.diagnostics().await);
    assert_eq!(r.settled(), [("complete".into(), r.original.result_id)]);
    r.driver.stop().await.unwrap();
}

/// Task a74ce96e (aq-worker PR #386): BEHIND under strict checks with green
/// checks. Delivery asks GitHub to update the branch, waits for the checks
/// of the updated head and merges that head; the stale head is never merged.
#[tokio::test]
async fn a_behind_green_pull_request_is_updated_rechecked_and_merged_at_the_new_head() {
    let r = opening().await;
    let updated = oid('e');
    *r.fake.mergeability.lock().unwrap() = Mergeability::Behind;
    *r.fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    *r.fake.refresh_to.lock().unwrap() = Some(updated.clone());

    let asked = r
        .drive(20, |r| !logged(r, "update-branch").is_empty())
        .await;
    assert!(asked, "no update-branch: {}", r.diagnostics().await);
    assert_eq!(
        logged(&r, "update-branch"),
        [format!("update-branch 7 {}", oid('a'))]
    );
    // The updated head's checks run: nothing merges while they are pending.
    r.drive(4, |_| false).await;
    assert!(logged(&r, "merge ").is_empty(), "{}", r.diagnostics().await);
    let waits = r.operations("pull_request.await_checks").await;
    assert_eq!(waits.last().unwrap().1, "running", "{waits:?}");

    *r.fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    let merged = r.drive(20, |r| !logged(r, "merge ").is_empty()).await;
    assert!(merged, "no merge: {}", r.diagnostics().await);
    assert_eq!(logged(&r, "merge "), [format!("merge squash {updated}")]);
    assert_eq!(logged(&r, "update-branch").len(), 1);
    r.drive(10, |_| false).await;
    assert!(r.delivered().await, "{}", r.diagnostics().await);
    assert_eq!(r.settled(), [("complete".into(), r.original.result_id)]);
    r.driver.stop().await.unwrap();
}

/// Behind with pending or failing required checks: no update and no merge.
#[tokio::test]
async fn a_behind_pull_request_without_green_checks_is_neither_updated_nor_merged() {
    for checks in [
        (ChecksState::Pending, vec![]),
        (ChecksState::Failed, vec!["lint".to_owned()]),
    ] {
        let r = opening().await;
        *r.fake.mergeability.lock().unwrap() = Mergeability::Behind;
        *r.fake.refresh_to.lock().unwrap() = Some(oid('e'));
        *r.fake.checks.lock().unwrap() = checks.clone();
        r.drive(10, |_| false).await;
        assert!(logged(&r, "update-branch").is_empty(), "{checks:?}");
        assert!(logged(&r, "merge ").is_empty(), "{checks:?}");
        assert!(r.settled().is_empty(), "{checks:?}");
        r.driver.stop().await.unwrap();
    }
}

/// Behind and green but held: an owner's draft holds the result before it is
/// published, and a policy hold (unmet task dependencies) holds it before the
/// merge. Neither merges.
#[tokio::test]
async fn a_held_behind_green_pull_request_is_not_merged() {
    // Owner draft: held before publication, so nothing is updated either.
    let r = opening().await;
    *r.fake.mergeability.lock().unwrap() = Mergeability::Behind;
    *r.fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    *r.fake.refresh_to.lock().unwrap() = Some(oid('e'));
    *r.fake.owner_draft.lock().unwrap() = true;
    r.drive(10, |_| false).await;
    assert!(logged(&r, "update-branch").is_empty());
    assert!(logged(&r, "merge ").is_empty());
    assert!(r.settled().is_empty());
    r.driver.stop().await.unwrap();

    // Policy hold: the merge is refused before it reaches the forge.
    let r = opening().await;
    *r.fake.mergeability.lock().unwrap() = Mergeability::Behind;
    *r.fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    *r.fake.refresh_to.lock().unwrap() = Some(oid('e'));
    *r.fake.dependencies_unmet.lock().unwrap() = true;
    r.drive(4, |r| !logged(r, "update-branch").is_empty()).await;
    *r.fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    r.drive(10, |_| false).await;
    assert!(logged(&r, "merge ").is_empty(), "{}", r.diagnostics().await);
    assert!(r.settled().is_empty());
    let reason: Option<String> =
        sqlx::query_scalar("SELECT reason FROM delivery_decisions WHERE result_id=$1")
            .bind(r.original.result_id)
            .fetch_optional(&r.h.pool().await)
            .await
            .unwrap();
    assert_eq!(reason.as_deref(), Some("task_dependencies_unmet"));
    r.driver.stop().await.unwrap();
}

/// `playbook.driver.recover` on the production state of PR #386: published,
/// open, BEHIND and green, its check wait running while another step holds
/// the repository's refresh slot. Since 22a14ccd the wait still looks at its
/// pull request each poll (it only yields the refresh), so recovery finds no
/// stalled fence to list for the result, and delivery itself updates the
/// branch, waits for the new head's checks and merges it once the slot frees.
#[tokio::test]
async fn recover_on_a_behind_green_wait_lists_nothing_and_delivery_merges_it() {
    let r = opening().await;
    let updated = oid('e');
    *r.fake.mergeability.lock().unwrap() = Mergeability::Behind;
    *r.fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    *r.fake.refresh_to.lock().unwrap() = Some(updated.clone());
    for _ in 0..80 {
        r.driver.quantum().await.unwrap();
        if r.checking().await.is_some() {
            break;
        }
    }
    let pool = r.h.pool().await;
    let holder = hold_refresh_slot(&pool).await;
    r.drive(6, |_| false).await;
    let waits = r.operations("pull_request.await_checks").await;
    assert_eq!(
        waits.last().map(|w| w.1.as_str()),
        Some("running"),
        "{waits:?}"
    );
    assert!(logged(&r, "update-branch").is_empty(), "the slot is held");

    let report = r.driver.recover_report(None).await.unwrap();
    let result = r.original.result_id.to_string();
    let listed = (report["unresolved"].as_array().unwrap().iter())
        .any(|u| u["result"].as_str() == Some(result.as_str()));
    assert!(!listed, "{report}");
    sqlx::Connection::close(holder).await.unwrap();

    let asked = r
        .drive(10, |r| !logged(r, "update-branch").is_empty())
        .await;
    assert!(asked, "no update-branch: {}", r.diagnostics().await);
    *r.fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    let merged = r.drive(20, |r| !logged(r, "merge ").is_empty()).await;
    assert!(merged, "no merge: {}", r.diagnostics().await);
    assert_eq!(logged(&r, "merge "), [format!("merge squash {updated}")]);
    r.drive(10, |_| false).await;
    assert!(r.delivered().await, "{}", r.diagnostics().await);
    assert_eq!(r.settled(), [("complete".into(), r.original.result_id)]);
    r.driver.stop().await.unwrap();
}
