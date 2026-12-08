//! `pull_request.merge` into a base branch that requires a merge queue.
use super::*;
use crate::policy::{GitHubAdapter, QueueWait};

/// 2026-11-26T00:00:00Z: the merge began here.
const SINCE_MS: i64 = 1_795_651_200_000;
const AFTER: &str = "2026-11-26T00:05:00Z";
const BEFORE: &str = "2026-11-25T23:55:00Z";

async fn merge(delivery: &Delivery, give_up: bool, check_log_bytes: u64) -> Step {
    delivery
        .pull_request_merge(
            TaskOperation::new(Uuid::from_u128(6), &target(), TASK),
            7,
            MergeGuard {
                method: MergeMethod::Merge,
                expected_head: &sha('a'),
                result_head: None,
                queue: QueueWait {
                    since_ms: SINCE_MS,
                    give_up,
                    ..QueueWait::default()
                },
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
    let mut look = queue_look(
        true,
        None,
        Some(("RemovedFromMergeQueueEvent", "failed_checks", AFTER)),
    );
    look["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"][0]["beforeCommit"] =
        json!({"oid": sha('9')});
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
    let c = done(merge(&delivery, false, 4096).await);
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

#[tokio::test]
async fn queue_observation_requires_a_live_entry_on_the_exact_head() {
    let (app, mock) = app().await;
    mock.token(
        &format!("forge-{}", Uuid::new_v4()),
        Utc::now() + Span::hours(1),
    );
    for (head, live, expected_position) in [
        (sha('a'), true, Some(3)),
        (sha('b'), true, None),
        (sha('a'), false, None),
    ] {
        mock.reply(200, vec![], pull(7, json!({})));
        let mut look = queue_look(
            true,
            live.then_some("AWAITING_CHECKS"),
            Some(("AddedToMergeQueueEvent", "", AFTER)),
        );
        let pr = &mut look["data"]["repository"]["pullRequest"];
        pr["headRefOid"] = json!(head);
        if live {
            pr["mergeQueueEntry"]["position"] = json!(3);
        }
        mock.reply(200, vec![], look);
        let mut observation = crate::policy::MergeObservation::default();
        let outcome = app
            .merge_observed(
                &target().github,
                7,
                MergeMethod::Merge,
                &sha('a'),
                "main",
                QueueWait {
                    since_ms: SINCE_MS,
                    give_up: false,
                    ..QueueWait::default()
                },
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
        "id": "PR_7", "isMergeQueueEnabled": true, "state": "OPEN",
        "headRefOid": head, "baseRefName": "main", "baseRefOid": sha('c'),
        "mergeQueueEntry": null, "timelineItems": {"nodes": events}
    }}}})
}

#[tokio::test]
async fn invalid_queue_events_require_a_distinct_admission_and_enqueue_the_exact_head() {
    use crate::policy::{MergeOutcome, QueueAction, QueueRemoval};

    let (app, mock) = app().await;
    mock.token("fixture", Utc::now() + Span::hours(1));
    let repo = target().github;
    let old = event("old", BEFORE, Some("invalid_merge_commit"));
    let first = event("first", AFTER, Some("invalid_merge_commit"));
    let added = event("retried", AFTER, None);
    let repeated = event("repeated", AFTER, Some("invalid_merge_commit"));
    let removed = event("manual", AFTER, Some("manual"));
    let anchor = |id: &str| QueueRemoval {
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
    for login in [None, Some("maintainer")] {
        let mut manual = removed.clone();
        if let Some(login) = login {
            manual["actor"] = json!({"login": login});
        }
        look(&refreshed, &[repeated.clone(), manual]);
        assert_eq!(
            merge(&refreshed, enqueue_action).await.unwrap(),
            MergeOutcome::QueueRemovedManually {
                actor: login.map(str::to_owned)
            }
        );
    }
    look(&refreshed, std::slice::from_ref(&repeated));
    enqueue(&mock);
    assert_eq!(
        merge(&refreshed, enqueue_action).await.unwrap(),
        MergeOutcome::Queued
    );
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
    use crate::policy::QueueRemoval;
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
    let removal = QueueRemoval {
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
