//! `pull_request.merge` into a base branch that requires a merge queue.
use super::*;
use crate::policy::{GitHubAdapter, QueueWait};

mod live_target;
mod migration_wait;

/// 2026-11-26T00:00:00Z: the merge began here.
const SINCE_MS: i64 = 1_795_651_200_000;
const AFTER: &str = "2026-11-26T00:05:00Z";
const BEFORE: &str = "2026-11-25T23:55:00Z";

async fn merge(delivery: &Delivery, give_up: bool, check_log_bytes: u64) -> Step {
    let queue = QueueWait {
        since_ms: SINCE_MS,
        give_up,
        ..QueueWait::default()
    };
    merge_with(delivery, queue, check_log_bytes).await
}
async fn merge_with(delivery: &Delivery, queue: QueueWait<'_>, check_log_bytes: u64) -> Step {
    delivery
        .pull_request_merge(
            TaskOperation::new(Uuid::from_u128(6), &target(), TASK),
            7,
            MergeGuard {
                method: MergeMethod::Merge,
                expected_head: &sha('a'),
                result_head: None,
                queue,
                check_log_bytes,
            },
        )
        .await
}
fn queued(mock: &Mock, entry: Option<&str>, last: Option<(&str, &str, &str)>) {
    mock.reply(200, vec![], pull(7, json!({})));
    mock.reply(200, vec![], queue_look(true, entry, last));
}
fn removed(mock: &Mock, reason: &'static str) {
    queued(
        mock,
        None,
        Some(("RemovedFromMergeQueueEvent", reason, AFTER)),
    );
}
fn enqueue(mock: &Mock) {
    mock.reply(
        200,
        vec![],
        json!({"data": {"enqueuePullRequest": {"mergeQueueEntry": {"state": "QUEUED"}}}}),
    );
}
fn graphql_bodies(mock: &Mock) -> Vec<Value> {
    mock.seen()
        .iter()
        .filter(|r| r.path == "/api/graphql")
        .map(|r| r.body.clone())
        .collect()
}

#[tokio::test]
async fn a_head_move_between_the_pull_and_queue_reads_is_a_typed_refusal() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    mock.reply(200, vec![], pull(7, json!({})));
    let mut look = queue_look(true, None, None);
    look["data"]["repository"]["pullRequest"]["headRefOid"] = json!(sha('e'));
    mock.reply(200, vec![], look);
    let refused = done(merge(&delivery, false, 0).await);
    assert_eq!(
        (refused.outcome, refused.output),
        ("refused", json!({"reason":"head_changed"}))
    );
    assert_eq!(graphql_bodies(&mock).len(), 1);
    assert!(git.operations().is_empty());
}

#[tokio::test]
async fn a_head_move_at_enqueue_is_a_typed_refusal_after_the_pinned_write() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    queued(&mock, None, None);
    mock.reply(
        200,
        vec![],
        json!({"data":null,"errors":[{"type":"UNPROCESSABLE","message":"Head changed"}]}),
    );
    let mut moved = pull(7, json!({}));
    moved["head"]["sha"] = json!(sha('e'));
    mock.reply(200, vec![], moved);
    let refused = done(merge(&delivery, false, 0).await);
    assert_eq!(
        (refused.outcome, refused.output),
        ("refused", json!({"reason":"head_changed"}))
    );
    assert_eq!(graphql_bodies(&mock)[1]["variables"]["head"], sha('a'));
    assert!(git.operations().is_empty());
}

#[tokio::test]
async fn delivery_refuses_migrations_that_collide_with_main_or_break_catalog_order() {
    for (names, expected) in [
        (vec!["0285_task.sql"], Some("expected 0290")),
        (vec!["0291_task.sql"], Some("expected 0290")),
        (
            vec!["0290_first.sql", "0290_second.sql"],
            Some("expected 0291"),
        ),
        (vec!["0290_task.sql"], None),
    ] {
        let git = FakeGit::start(healthy);
        let (delivery, mock) = delivery(&git).await;
        mock.scripted_catalog
            .store(true, std::sync::atomic::Ordering::Relaxed);
        queued(&mock, None, None);
        let catalog = |files: &[&str]| {
            json!(
                files
                    .iter()
                    .map(|name| json!({
                        "path": format!("crates/aq-server/migrations/{name}")
                    }))
                    .collect::<Vec<_>>()
            )
        };
        mock.reply(200, vec![], catalog(&names));
        mock.reply(200, vec![], catalog(&["0285_main.sql", "0289_latest.sql"]));
        mock.reply(200, vec![], json!({"merge_base_commit":{"sha":sha('c')}}));
        mock.reply(200, vec![], catalog(&["0284_common.sql"]));

        if let Some(expected) = expected {
            let refused = done(merge(&delivery, false, 0).await);
            assert_eq!(refused.outcome, "conflict");
            assert_eq!(refused.diagnostic, Some("migration_order_conflict"));
            assert!(refused.detail.unwrap().contains(expected));
            assert_eq!(graphql_bodies(&mock).len(), 1, "queue read only");
            assert!(!paths(&mock).iter().any(|(method, _)| method == "PUT"));
        } else {
            mock.reply(
                200,
                vec![],
                json!({"data":{"repository":{"ref":{"target":{"oid":sha('d')}},"mergeQueue":{"entries":{
                    "nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}
                }}}}}),
            );
            enqueue(&mock);
            assert!(matches!(merge(&delivery, false, 0).await, Step::Retry(_)));
            assert!(
                graphql_bodies(&mock).last().unwrap()["query"]
                    .as_str()
                    .unwrap()
                    .contains("enqueuePullRequest")
            );
        }
        assert!(git.operations().is_empty());
    }
}

#[tokio::test]
async fn a_merge_queue_merge_is_enqueued_at_the_head_and_completes_when_github_merges() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    // Behind is no obstacle: the queue builds onto main itself.
    mock.reply(200, vec![], pull(7, json!({"mergeable_state": "behind"})));
    mock.reply(200, vec![], queue_look(true, None, None));
    enqueue(&mock);
    assert!(matches!(merge(&delivery, false, 0).await, Step::Retry(_)));
    let enqueue = graphql_bodies(&mock)[1].clone();
    assert!(
        enqueue["query"]
            .as_str()
            .unwrap()
            .contains("enqueuePullRequest")
    );
    assert_eq!(
        enqueue["variables"],
        json!({"id": "PR_7", "head": sha('a')})
    );

    // Queued, and an entry whose removal GitHub has not shown yet, are waited on.
    queued(
        &mock,
        Some("AWAITING_CHECKS"),
        Some(("AddedToMergeQueueEvent", "", AFTER)),
    );
    assert!(matches!(merge(&delivery, false, 0).await, Step::Retry(_)));
    queued(&mock, None, Some(("AddedToMergeQueueEvent", "", AFTER)));
    assert!(matches!(merge(&delivery, false, 0).await, Step::Retry(_)));
    removed(&mock, "merged");
    assert!(matches!(merge(&delivery, false, 0).await, Step::Retry(_)));
    assert!(git.operations().is_empty());

    mock.reply(
        200,
        vec![],
        pull(
            7,
            json!({"state": "closed", "merged": true, "merge_commit_sha": sha('d')}),
        ),
    );
    let c = done(merge(&delivery, false, 0).await);
    assert_eq!((c.outcome, c.output), ("merged", json!({})));
    assert_eq!(git.operations(), ["ref.delete"]);
    assert_eq!(graphql_bodies(&mock).len(), 5, "one enqueue, four looks");
    assert!(
        !paths(&mock).iter().any(|(m, _)| m == "PUT"),
        "never a direct merge"
    );
}

#[tokio::test]
async fn a_removal_maps_onto_conflict_not_mergeable_or_a_new_enqueue() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    removed(&mock, "merge_conflict");
    let c = done(merge(&delivery, false, 0).await);
    assert_eq!((c.outcome, c.diagnostic), ("conflict", None));
    // No failed checks recorded: the delivery playbook returns it as a merge conflict.
    assert!(c.pull_request.is_none());
    removed(&mock, "manual");
    let manual = done(merge(&delivery, false, 0).await);
    assert_eq!(manual.outcome, "not_mergeable");
    assert_eq!(manual.diagnostic, Some("merge_queue_manual_removal"));
    // A removal before this merge began is an earlier merge's: enqueue again.
    queued(
        &mock,
        None,
        Some(("RemovedFromMergeQueueEvent", "manual", BEFORE)),
    );
    enqueue(&mock);
    assert!(matches!(merge(&delivery, false, 0).await, Step::Retry(_)));
    // GitHub refuses the enqueue (a required check has not passed).
    queued(&mock, None, None);
    mock.reply(
        200,
        vec![],
        json!({"data": null, "errors": [{"type": "UNPROCESSABLE", "message": "Pull request is not mergeable"}]}),
    );
    mock.reply(200, vec![], pull(7, json!({})));
    assert_eq!(
        done(merge(&delivery, false, 0).await).outcome,
        "not_mergeable"
    );
    // A moved or conflicting head is refused before the queue is asked.
    mock.reply(
        200,
        vec![],
        pull(7, json!({"head": {"ref": "x", "sha": sha('b')}})),
    );
    let c = done(merge(&delivery, false, 0).await);
    assert_eq!(
        (c.outcome, c.output),
        ("refused", json!({"reason": "head_changed"}))
    );
    assert!(git.operations().is_empty());
}

/// GitHub names a merge group's branch after the base commit it was built on
/// (`gh-readonly-queue/main/pr-7-<base>`), not the pull request's head; the
/// removal event names the group commit itself (`beforeCommit`), which is
/// what is read (incident 2026-11-29: #366 and #368, no names, no log).
#[tokio::test]
async fn failed_merge_group_checks_return_conflict_with_the_names_and_the_log() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    let anchor = crate::InvalidQueueRemoval {
        id: "invalid".into(),
        created_at_ms: chrono::DateTime::parse_from_rfc3339(AFTER)
            .unwrap()
            .timestamp_millis(),
    };
    let mut failed = event("failed", AFTER, Some("failed_checks"));
    failed["beforeCommit"] = json!({"oid": sha('9')});
    let look = recovery_look(&sha('a'), &[failed]);
    mock.reply(200, vec![], pull(7, json!({})));
    mock.reply(200, vec![], look);
    let group = json!({"total_count": 2, "check_runs": [
        {"id": 9, "name": "unit", "status": "completed", "conclusion": "failure"},
        {"id": 8, "name": "lint", "status": "completed", "conclusion": "success"}]});
    mock.reply(200, vec![], json!([]));
    mock.reply(200, vec![], json!({"name": "main", "protected": false}));
    mock.reply(200, vec![], group.clone());
    mock.reply(200, vec![], no_statuses());
    // The log read lists the group's runs again and follows the job's redirect.
    mock.reply(200, vec![], group);
    mock.reply(
        302,
        vec![("location", "/blob/job-9.log".to_string())],
        json!({}),
    );
    mock.reply(
        200,
        vec![],
        json!("compiling\n        FAIL [   0.10s] it_server commands::every_route\nthread 'commands::every_route' panicked at tests/commands.rs:377:5:\nnew routes are not listed\n\nwarning: done\n"),
    );
    let c = done(
        merge_with(
            &delivery,
            QueueWait {
                since_ms: SINCE_MS,
                action: crate::QueueAction::Observe(&anchor),
                ..QueueWait::default()
            },
            4096,
        )
        .await,
    );
    assert_eq!(
        (c.outcome, c.output, c.diagnostic),
        ("conflict", json!({}), Some("merge_group_failed"))
    );
    let pr = c.pull_request.unwrap();
    assert_eq!(
        (pr.checks_state, pr.checks_failed),
        ("failed", vec!["unit".to_string()])
    );
    let log = pr.checks_log.unwrap();
    assert_eq!(log.head, sha('a'), "kept for the head the group tested");
    assert!(
        log.tail
            .contains("FAIL [   0.10s] it_server commands::every_route")
            && log
                .tail
                .contains("panicked at tests/commands.rs:377:5:\nnew routes are not listed")
            && !log.tail.contains("warning: done"),
        "{}",
        log.tail
    );
    let seen = mock.seen();
    assert!(!seen.iter().any(|r| r.path.ends_with("/actions/runs")));
    assert!(seen.iter().any(|r| {
        r.path
            .ends_with(&format!("/commits/{}/check-runs", sha('9')))
    }));
    drop(seen);
    assert!(git.operations().is_empty());
}

/// P37: a pull request whose merge group failed a required check can sit at
/// the head of the queue (X7a, 40 minutes). The wait reads the group's checks
/// at each look, ends at the first failed one and takes the entry out itself.
#[tokio::test]
async fn a_live_entry_whose_merge_group_failed_is_dequeued_at_the_next_look() {
    for (conclusion, failed) in [("failure", true), ("null", false)] {
        let git = FakeGit::start(healthy);
        let (delivery, mock) = delivery(&git).await;
        mock.reply(200, vec![], pull(7, json!({})));
        let mut look = queue_look(true, Some("AWAITING_CHECKS"), None);
        look["data"]["repository"]["pullRequest"]["mergeQueueEntry"]["headCommit"] =
            json!({"oid": sha('9')});
        mock.reply(200, vec![], look);
        let (status, conclusion) = match conclusion {
            "null" => ("in_progress", Value::Null),
            done => ("completed", json!(done)),
        };
        mock.reply(200, vec![], json!([]));
        mock.reply(200, vec![], json!({"name": "main", "protected": false}));
        mock.reply(
            200,
            vec![],
            json!({"total_count": 1, "check_runs": [
            {"id": 9, "name": "unit", "status": status, "conclusion": conclusion}]}),
        );
        mock.reply(200, vec![], no_statuses());
        if failed {
            mock.reply(
                200,
                vec![],
                json!({"data": {"dequeuePullRequest": {"mergeQueueEntry": {"state": "QUEUED"}}}}),
            );
            let c = done(merge(&delivery, false, 0).await);
            assert_eq!(
                (c.outcome, c.diagnostic),
                ("conflict", Some("merge_group_failed"))
            );
            let pr = c.pull_request.unwrap();
            assert_eq!(
                (pr.checks_state, pr.checks_failed),
                ("failed", vec!["unit".to_string()])
            );
            let bodies = graphql_bodies(&mock);
            assert!(
                bodies.last().unwrap()["query"]
                    .as_str()
                    .unwrap()
                    .contains("dequeuePullRequest")
            );
            assert_eq!(bodies.last().unwrap()["variables"]["id"], "PR_7");
        } else {
            assert!(matches!(merge(&delivery, false, 0).await, Step::Retry(_)));
            assert!(
                !graphql_bodies(&mock)
                    .iter()
                    .any(|b| b["query"].as_str().unwrap().contains("dequeuePullRequest"))
            );
        }
        assert!(mock.seen().iter().any(|r| {
            r.path
                .ends_with(&format!("/commits/{}/check-runs", sha('9')))
        }));
        assert!(git.operations().is_empty());
    }
}

#[tokio::test]
async fn a_merge_past_its_deadline_observes_existing_entries_without_mutating_the_queue() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    for state in ["QUEUED", "AWAITING_CHECKS", "LOCKED"] {
        queued(
            &mock,
            Some(state),
            Some(("AddedToMergeQueueEvent", "", AFTER)),
        );
        assert!(matches!(merge(&delivery, true, 0).await, Step::Retry(_)));
    }
    // Not in the queue: nothing is enqueued once the wait is over.
    queued(&mock, None, None);
    assert_eq!(
        done(merge(&delivery, true, 0).await).outcome,
        "not_mergeable"
    );
    assert_eq!(graphql_bodies(&mock).len(), 4);
    assert!(
        graphql_bodies(&mock)
            .iter()
            .all(|body| body["query"].as_str().unwrap().starts_with("query"))
    );
    assert!(git.operations().is_empty());
}

fn event(id: &str, at: &str, reason: Option<&str>) -> Value {
    match reason {
        Some(reason) => json!({
            "__typename": "RemovedFromMergeQueueEvent", "id": id, "createdAt": at, "reason": reason
        }),
        None => json!({"__typename": "AddedToMergeQueueEvent", "id": id, "createdAt": at}),
    }
}

fn recovery_look(head: &str, events: &[Value]) -> Value {
    json!({"data": {"repository": {"pullRequest": {
        "id": "PR_7", "isDraft": false, "isMergeQueueEnabled": true, "state": "OPEN",
        "headRefOid": head, "baseRefName": "main", "baseRefOid": sha('c'), "baseRef":live_base(),
        "mergeQueueEntry": null, "timelineItems": {"nodes": events}
    }}}})
}

#[tokio::test]
async fn invalid_queue_events_require_a_distinct_admission_and_enqueue_the_exact_head() {
    use crate::policy::{InvalidQueueRemoval, MergeOutcome, QueueAction};

    let (app, mock) = app().await;
    mock.token("fixture", Utc::now() + Span::hours(1));
    let repo = target().github;
    let old = event("old", BEFORE, Some("invalid_merge_commit"));
    let first = event("first", AFTER, Some("invalid_merge_commit"));
    let added = event("retried", AFTER, None);
    let repeated = event("repeated", AFTER, Some("invalid_merge_commit"));
    let mut removed = event("manual", AFTER, Some("manual"));
    removed["actor"] = json!({"login": "maintainer"});
    let anchor = |id: &str| InvalidQueueRemoval {
        id: id.into(),
        created_at_ms: chrono::DateTime::parse_from_rfc3339(AFTER)
            .unwrap()
            .timestamp_millis(),
    };
    let first_removal = anchor("first");
    let observe = QueueAction::Observe(&first_removal);
    let look = |head: &str, timeline: &[Value]| {
        mock.reply(
            200,
            vec![],
            pull(7, json!({"head":{"ref":"aq/task","sha":head}})),
        );
        mock.reply(200, vec![], recovery_look(head, timeline));
    };
    let merge = |head, action| {
        app.merge(
            &repo,
            7,
            MergeMethod::Merge,
            head,
            "main",
            QueueWait {
                since_ms: SINCE_MS,
                action,
                ..QueueWait::default()
            },
        )
    };

    let original = sha('a');
    look(&original, std::slice::from_ref(&first));
    assert_eq!(
        merge(&original, QueueAction::Normal).await.unwrap(),
        MergeOutcome::InvalidMergeCommit(first_removal.clone())
    );
    look(&original, &[first.clone(), repeated.clone()]);
    assert_eq!(
        merge(&original, observe).await.unwrap(),
        MergeOutcome::Queued
    );
    look(&original, std::slice::from_ref(&first));
    assert_eq!(
        merge(&original, observe).await.unwrap(),
        MergeOutcome::QueueReady
    );
    look(&original, &[first.clone(), added.clone(), repeated.clone()]);
    let second_removal = anchor("repeated");
    assert_eq!(
        merge(&original, observe).await.unwrap(),
        MergeOutcome::InvalidMergeCommit(second_removal.clone())
    );

    let refreshed = sha('e');
    let enqueue_action = QueueAction::Enqueue(&second_removal);
    look(&refreshed, std::slice::from_ref(&old));
    assert_eq!(
        merge(&refreshed, enqueue_action).await.unwrap(),
        MergeOutcome::EnqueueDeferred
    );
    look(&refreshed, std::slice::from_ref(&repeated));
    enqueued_at(&mock, AFTER, &refreshed);
    assert_eq!(
        merge(&refreshed, enqueue_action).await.unwrap(),
        MergeOutcome::Enqueued {
            enqueued_at_ms: second_removal.created_at_ms,
        }
    );
    look(&refreshed, &[repeated.clone(), removed]);
    assert_eq!(
        merge(&refreshed, enqueue_action).await.unwrap(),
        MergeOutcome::QueueRemovedManually {
            removal: crate::QueueRemoval {
                actor: Some("maintainer".into()),
                actor_id: None,
                removed_at_ms: second_removal.created_at_ms,
                provenance: crate::RemovalProvenance::Unknown,
            },
        }
    );
    look(&refreshed, &[event("anonymous", AFTER, Some("manual"))]);
    assert!(matches!(
        merge(&refreshed, enqueue_action).await.unwrap(),
        MergeOutcome::QueueRemovedManually {
            removal: crate::QueueRemoval { actor: None, .. }
        }
    ));
    let enqueues: Vec<_> = graphql_bodies(&mock)
        .into_iter()
        .filter(|body| {
            body["query"]
                .as_str()
                .unwrap()
                .contains("enqueuePullRequest")
        })
        .collect();
    assert_eq!(enqueues.len(), 1);
    assert_eq!(
        enqueues[0]["variables"],
        json!({"id":"PR_7","head":refreshed})
    );

    // Loss of the queue rule is a gate for recovery, even on a mergeable PR.
    mock.reply(200, vec![], pull(7, json!({})));
    no_queue(&mock);
    assert!(matches!(
        merge(&original, observe).await.unwrap(),
        MergeOutcome::NotMergeable { .. }
    ));
    mock.reply(200, vec![], pull(7, json!({"state": "closed"})));
    assert!(matches!(
        merge(&original, observe).await.unwrap(),
        MergeOutcome::Refused {
            reason: crate::policy::MergeRefusal::Closed,
            ..
        }
    ));
    mock.reply(200, vec![], pull(7, json!({"mergeable": false})));
    assert_eq!(
        merge(&original, observe).await.unwrap(),
        MergeOutcome::Conflict
    );
    assert!(!paths(&mock).iter().any(|(method, _)| method == "PUT"));
}

#[tokio::test]
async fn invalid_queue_refresh_is_fenced_to_the_same_repository_branch_and_removal() {
    use crate::policy::InvalidQueueRemoval;
    let (app, mock) = app().await;
    mock.token("fixture", Utc::now() + Span::hours(1));
    let repo = target().github;
    let head = sha('a');
    let pull_at = |repo: &str| {
        pull(
            7,
            json!({
                "head": {"ref": format!("aq/{TASK}"), "sha": head, "repo": {"full_name": repo}}
            }),
        )
    };
    mock.reply(200, vec![], pull_at("Acme/widgets"));
    let pr = app.pull_request(&repo, 7).await.unwrap();
    let removal = InvalidQueueRemoval {
        id: "repeated".into(),
        created_at_ms: SINCE_MS,
    };
    let branch = crate::commands::task_branch(TASK);

    mock.reply(200, vec![], pull_at("Someone/widgets"));
    assert!(
        app.refresh_queue_branch(&repo, &pr, &branch, &removal)
            .await
            .is_err()
    );
    mock.reply(200, vec![], pull_at("Acme/widgets"));
    mock.reply(
        200,
        vec![],
        recovery_look(&head, &[event("manual", AFTER, Some("manual"))]),
    );
    assert!(
        app.refresh_queue_branch(&repo, &pr, &branch, &removal)
            .await
            .is_err()
    );
    mock.reply(200, vec![], pull_at("Acme/widgets"));
    mock.reply(
        200,
        vec![],
        recovery_look(
            &head,
            &[event("repeated", AFTER, Some("invalid_merge_commit"))],
        ),
    );
    mock.reply(202, vec![], json!({}));
    app.refresh_queue_branch(&repo, &pr, &branch, &removal)
        .await
        .unwrap();

    let seen = mock.seen();
    let writes: Vec<_> = seen.iter().filter(|r| r.method == "PUT").collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(
        writes[0].path,
        "/api/v3/repos/Acme/widgets/pulls/7/update-branch"
    );
    assert_eq!(writes[0].body, json!({"expected_head_sha": head}));
}

/// GitHub's clock 10 minutes behind the host's: AQ's enqueue at 23:50 GitHub
/// time, after the host accepted the merge at 00:00 host time.
const ENQUEUED_AT: &str = "2026-11-25T23:50:00Z";
const ENQUEUED_MS: i64 = SINCE_MS - 10 * 60 * 1000;
/// AQ's own GitHub App bot user ID (`delivery-limits.pr_head_owner_id`).
const AQ_APP: u64 = 42;

fn enqueued_at(mock: &Mock, at: &str, head: &str) {
    mock.reply(
        200,
        vec![],
        json!({"data": {"enqueuePullRequest": {"mergeQueueEntry": {
            "state": "QUEUED", "enqueuedAt": at, "headCommit": {"oid": head}}}}}),
    );
}
/// A `manual` removal at `at` (GitHub's clock) by `login` with user ID `id`.
fn removed_by(mock: &Mock, at: &str, login: &str, id: Option<u64>) {
    let mut look = queue_look(
        true,
        None,
        Some(("RemovedFromMergeQueueEvent", "manual", at)),
    );
    look["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"][0]["actor"] =
        json!({"login": login, "databaseId": id});
    mock.reply(200, vec![], pull(7, json!({})));
    mock.reply(200, vec![], look);
}
fn recorded(give_up: bool, enqueued_at_ms: Option<i64>) -> QueueWait<'static> {
    QueueWait {
        since_ms: SINCE_MS,
        give_up,
        enqueued_at_ms,
        aq_actor_id: Some(AQ_APP),
        ..QueueWait::default()
    }
}

/// The enqueue answers GitHub's own enqueue time for the entry at exactly the
/// expected head; the host keeps it with the operation. An answer for another
/// head, or without a time, is waited on but proves nothing.
#[tokio::test]
async fn an_enqueue_reports_githubs_enqueue_time_for_the_exact_head() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    queued(&mock, None, None);
    enqueued_at(&mock, ENQUEUED_AT, &sha('a'));
    let step = merge(&delivery, false, 0).await;
    assert_eq!(step, Step::Retry("enqueued in the merge queue".into()));
    let asked = graphql_bodies(&mock)[1]["query"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(asked.contains("enqueuedAt") && asked.contains("headCommit{oid}"));

    queued(&mock, None, None);
    enqueued_at(&mock, ENQUEUED_AT, &sha('b'));
    assert_eq!(
        merge(&delivery, false, 0).await,
        Step::Retry("in the merge queue".into())
    );
    queued(&mock, None, None);
    enqueue(&mock);
    assert_eq!(
        merge(&delivery, false, 0).await,
        Step::Retry("in the merge queue".into())
    );
    assert!(git.operations().is_empty());
}

/// Once the operation has recorded its enqueue, queue events count from
/// GitHub's enqueue time on GitHub's clock, whatever the host's clock says
/// and across a restart (the bound comes from the record, not the process).
#[tokio::test]
async fn the_recorded_enqueue_bounds_queue_events_on_githubs_clock() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    // 23:55 GitHub time is after AQ's enqueue though before the host's
    // acceptance: it is this operation's removal, not an earlier one.
    removed_by(&mock, BEFORE, "owner", Some(7));
    let c = done(merge_with(&delivery, recorded(false, Some(ENQUEUED_MS)), 0).await);
    assert_eq!(
        (c.outcome, c.diagnostic),
        ("not_mergeable", Some("merge_queue_manual_removal"))
    );
    // A removal before the recorded enqueue is an earlier one's. Past the
    // deadline nothing is enqueued again; before it, the operation enqueues.
    removed_by(&mock, "2026-11-25T23:45:00Z", "owner", Some(7));
    assert_eq!(
        done(merge_with(&delivery, recorded(true, Some(ENQUEUED_MS)), 0).await).outcome,
        "not_mergeable"
    );
    removed_by(&mock, "2026-11-25T23:45:00Z", "owner", Some(7));
    enqueue(&mock);
    assert!(matches!(
        merge_with(&delivery, recorded(false, Some(ENQUEUED_MS)), 0).await,
        Step::Retry(_)
    ));
    // The enqueue's own event may carry the second before the entry's time.
    queued(
        &mock,
        None,
        Some(("AddedToMergeQueueEvent", "", "2026-11-25T23:49:59Z")),
    );
    assert_eq!(
        merge_with(&delivery, recorded(true, Some(ENQUEUED_MS)), 0).await,
        Step::Retry("in the merge queue".into())
    );
    // A live entry stays past the deadline: a runner backlog that keeps the
    // merge group waiting is no reason to take it out.
    queued(
        &mock,
        Some("AWAITING_CHECKS"),
        Some(("AddedToMergeQueueEvent", "", ENQUEUED_AT)),
    );
    assert!(matches!(
        merge_with(&delivery, recorded(true, Some(ENQUEUED_MS)), 0).await,
        Step::Retry(_)
    ));
    assert!(
        graphql_bodies(&mock)
            .iter()
            .filter(|b| b["query"].as_str().unwrap().starts_with("mutation"))
            .all(|b| b["query"].as_str().unwrap().contains("enqueuePullRequest")),
        "never a dequeue"
    );
    assert!(git.operations().is_empty());
}

/// Only AQ's App (by user ID) removing the entry this operation recorded it
/// enqueued is AQ's own removal. The same actor without the record (as for
/// #570 and #571, removed before records were kept), another actor, or an
/// unknown AQ App ID keeps unknown provenance and holds as an owner removal.
#[tokio::test]
async fn a_manual_removal_is_aqs_only_with_its_app_id_and_this_operations_enqueue() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    removed_by(&mock, AFTER, "agent-queue-train", Some(AQ_APP));
    let c = done(merge_with(&delivery, recorded(false, Some(ENQUEUED_MS)), 0).await);
    assert_eq!(
        (c.outcome, c.diagnostic),
        ("not_mergeable", Some("merge_queue_aq_removal"))
    );
    let detail = c.detail.unwrap();
    for part in [
        "actor agent-queue-train (GitHub user 42)",
        "removed pull request #7",
        &format!("at head {}", sha('a')),
        &Uuid::from_u128(6).to_string(),
        &format!("enqueued that head at {ENQUEUED_MS} ms"),
    ] {
        assert!(detail.contains(part), "{part}: {detail}");
    }

    let unknown = [
        // The bot's login and an elapsed deadline, without an enqueue record.
        (recorded(true, None), "agent-queue-train", Some(AQ_APP)),
        // Another actor, or one GitHub names without an ID.
        (recorded(false, Some(ENQUEUED_MS)), "owner", Some(7)),
        (
            recorded(false, Some(ENQUEUED_MS)),
            "agent-queue-train",
            None,
        ),
        // AQ's App ID unknown to the operation.
        (
            QueueWait {
                aq_actor_id: None,
                ..recorded(false, Some(ENQUEUED_MS))
            },
            "agent-queue-train",
            Some(AQ_APP),
        ),
    ];
    for (queue, login, id) in unknown {
        removed_by(&mock, AFTER, login, id);
        let c = done(merge_with(&delivery, queue, 0).await);
        assert_eq!(
            (c.outcome, c.diagnostic),
            ("not_mergeable", Some("merge_queue_manual_removal")),
            "{login} {id:?} {queue:?}"
        );
        assert!(c.detail.unwrap().contains("provenance unknown"));
    }
    assert!(git.operations().is_empty());
}

#[tokio::test]
async fn queue_observation_requires_a_live_entry_on_the_exact_head() {
    let (app, mock) = app().await;
    mock.token(
        &format!("forge-{}", Uuid::new_v4()),
        Utc::now() + Span::hours(1),
    );
    for (head, entry_head, expected_position) in [
        (sha('a'), Some(sha('a')), Some(3)),
        (sha('b'), Some(sha('a')), None),
        (sha('a'), Some(sha('b')), None),
        (sha('a'), None, None),
    ] {
        mock.reply(200, vec![], pull(7, json!({})));
        let mut look = queue_look(
            true,
            entry_head.as_ref().map(|_| "AWAITING_CHECKS"),
            Some(("AddedToMergeQueueEvent", "", AFTER)),
        );
        let pr = &mut look["data"]["repository"]["pullRequest"];
        pr["headRefOid"] = json!(head);
        let group = head == sha('a') && entry_head.as_ref().is_some_and(|e| *e != head);
        if let Some(entry_head) = entry_head {
            pr["mergeQueueEntry"]["position"] = json!(3);
            pr["mergeQueueEntry"]["headCommit"] = json!({"oid": entry_head});
        }
        mock.reply(200, vec![], look);
        if group {
            // The entry's group commit is read for failed checks: none yet.
            mock.reply(200, vec![], json!([]));
            mock.reply(200, vec![], json!({"name": "main", "protected": false}));
            mock.reply(200, vec![], json!({"total_count": 0, "check_runs": []}));
            mock.reply(200, vec![], no_statuses());
        }
        let mut observation = crate::policy::MergeObservation::default();
        let outcome = app
            .merge_observed(
                &target().github,
                7,
                MergeMethod::Merge,
                &sha('a'),
                "main",
                recorded(false, None),
                &mut observation,
            )
            .await
            .unwrap();
        assert_eq!(outcome, crate::policy::MergeOutcome::Queued);
        assert_eq!(
            observation.queue_entry.and_then(|entry| entry.position),
            expected_position
        );
    }
}

#[tokio::test]
async fn an_enqueue_reports_position_and_time_from_the_same_entry() {
    let (app, mock) = app().await;
    mock.token(
        &format!("forge-{}", Uuid::new_v4()),
        Utc::now() + Span::hours(1),
    );
    for (entry_head, expected) in [
        (
            sha('a'),
            crate::policy::MergeOutcome::Enqueued {
                enqueued_at_ms: ENQUEUED_MS,
            },
        ),
        (sha('b'), crate::policy::MergeOutcome::Queued),
    ] {
        queued(&mock, None, None);
        mock.reply(200, vec![], json!({"data": {"enqueuePullRequest": {"mergeQueueEntry": {
            "state": "QUEUED", "position": 4, "enqueuedAt": ENQUEUED_AT, "headCommit": {"oid": entry_head}
        }}}}));
        let mut observation = crate::policy::MergeObservation::default();
        let outcome = app
            .merge_observed(
                &target().github,
                7,
                MergeMethod::Merge,
                &sha('a'),
                "main",
                recorded(false, None),
                &mut observation,
            )
            .await
            .unwrap();
        assert_eq!(outcome, expected);
        assert_eq!(
            observation.queue_entry.map(|entry| entry.position),
            (entry_head == sha('a')).then_some(Some(4))
        );
    }
}

/// Automatic delivery uses the lower-level GraphQL helper. It must never
/// dispatch the owner/global-only pull_request.enqueue operator command.
#[tokio::test]
async fn automatic_enqueue_never_calls_the_operator_command() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    queued(&mock, None, None);
    enqueued_at(&mock, AFTER, &sha('a'));
    assert_eq!(
        merge(&delivery, false, 0).await,
        Step::Retry("enqueued in the merge queue".into())
    );
    let seen = mock.seen();
    let calls: Vec<_> = seen
        .iter()
        .skip(1)
        .map(|r| (r.method.as_str(), r.path.as_str()))
        .collect();
    assert_eq!(
        calls,
        [
            ("GET", "/api/v3/repos/Acme/widgets/pulls/7"),
            ("POST", "/api/graphql"),
            ("POST", "/api/graphql"),
        ]
    );
    assert!(seen.iter().all(
        |r| !r.path.contains("enqueue") && !r.body.to_string().contains("pull_request.enqueue")
    ));
    assert_eq!(
        seen.last().unwrap().body["variables"],
        json!({"id": "PR_7", "head": sha('a')})
    );
    assert!(git.operations().is_empty());
}
