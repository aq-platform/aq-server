//! Required checks that have not concluded on the head (live 2026-11-30,
//! museum #92): a check wait does not pass on them, and a merge GitHub
//! refuses only because of them waits instead of returning `not_mergeable`.
//! Each look is one scripted GitHub answer; nothing here depends on time.
use super::*;
use crate::policy::QueueWait;

const REQUIRED: [&str; 2] = ["build and test", "browser-smoke"];

/// One check wait look at pull request 7 (head `a`, open) whose base's
/// ruleset requires [`REQUIRED`]; the playbook names no checks itself.
async fn look(delivery: &Delivery, mock: &Mock, pr: Value, check_runs: Value) -> CheckPoll {
    mock.reply(200, vec![], pr.clone());
    mock.reply(200, vec![], pr);
    ruleset(mock, &REQUIRED);
    mock.reply(200, vec![], check_runs);
    mock.reply(200, vec![], no_statuses());
    delivery
        .await_checks_step(&target(), CheckRequest::new(7, None, 0), (1_000, 5_000))
        .await
}

#[tokio::test]
async fn a_check_wait_passes_only_once_every_required_check_on_the_head_succeeded() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    let open = || pull(7, json!({}));
    // Absent (just opened, only an unrequired check has run), queued, and
    // one of two concluded: the wait stays open.
    for check_runs in [
        runs(&[]),
        runs(&[("labeler", "completed", Some("success"))]),
        runs(&[
            ("labeler", "completed", Some("success")),
            ("build and test", "queued", None),
            ("browser-smoke", "queued", None),
        ]),
        runs(&[
            ("build and test", "completed", Some("success")),
            ("browser-smoke", "in_progress", None),
        ]),
    ] {
        let p = look(&delivery, &mock, open(), check_runs.clone()).await;
        assert!(p.completion.is_none(), "{check_runs}");
        let seen = p.observed.unwrap();
        assert_eq!(seen.checks_state, "pending", "{check_runs}");
        assert_eq!(seen.checks_head.as_deref(), Some(sha('a').as_str()));
    }
    // Every required check concluded success on the head: passed.
    let green = runs(&[
        ("build and test", "completed", Some("success")),
        ("browser-smoke", "completed", Some("success")),
    ]);
    let c = look(&delivery, &mock, open(), green)
        .await
        .completion
        .unwrap();
    assert_eq!((c.outcome, c.output), ("passed", json!({})));
    // A failed required check fails the wait, even with another still queued.
    let red = runs(&[
        ("build and test", "completed", Some("failure")),
        ("browser-smoke", "queued", None),
    ]);
    let c = look(&delivery, &mock, open(), red)
        .await
        .completion
        .unwrap();
    assert_eq!(
        (c.outcome, c.output),
        ("failed", json!({"names": ["build and test"]}))
    );
    assert!(git.operations().is_empty());
}

/// With no required name GitHub shows (no rule, no protection, no list), an
/// unrequired check that passed is not enough while GitHub still blocks the
/// pull request or has not computed whether it may merge.
#[tokio::test]
async fn an_unnamed_pass_waits_while_github_blocks_the_pull_request() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    let wait = async |pr: Value| {
        mock.reply(200, vec![], pr.clone());
        mock.reply(200, vec![], pr);
        mock.reply(200, vec![], json!([]));
        mock.reply(200, vec![], json!({"name": "main", "protected": false}));
        mock.reply(
            200,
            vec![],
            runs(&[("labeler", "completed", Some("success"))]),
        );
        mock.reply(200, vec![], no_statuses());
        delivery
            .await_checks_step(&target(), CheckRequest::new(7, None, 0), (1_000, 5_000))
            .await
    };
    for state in [
        json!({"mergeable_state": "blocked"}),
        json!({"mergeable": null, "mergeable_state": "unknown"}),
    ] {
        let p = wait(pull(7, state.clone())).await;
        assert!(p.completion.is_none(), "{state}");
        assert_eq!(p.observed.unwrap().checks_state, "pending", "{state}");
    }
    let c = wait(pull(7, json!({}))).await.completion.unwrap();
    assert_eq!(c.outcome, "passed");
}

async fn merge(delivery: &Delivery, give_up: bool) -> Step {
    delivery
        .pull_request_merge(
            TaskOperation::new(Uuid::from_u128(6), &target(), TASK),
            7,
            MergeGuard {
                method: MergeMethod::Merge,
                expected_head: &sha('a'),
                result_head: None,
                queue: QueueWait {
                    since_ms: 0,
                    give_up,
                    ..QueueWait::default()
                },
                check_log_bytes: 0,
            },
        )
        .await
}
/// Asked again because required checks have not concluded (not a failed read).
fn waits(step: &Step) -> bool {
    matches!(step, Step::Retry(why) if why == "required checks have not concluded")
}
/// A direct merge GitHub refuses (405) on a blocked pull request.
fn refused_direct(mock: &Mock) {
    let blocked = || pull(7, json!({"mergeable_state": "blocked"}));
    mock.reply(200, vec![], blocked());
    no_queue(mock);
    mock.reply(
        405,
        vec![],
        json!({"message": "Required status check \"build and test\" is expected."}),
    );
    mock.reply(200, vec![], blocked());
}

#[tokio::test]
async fn a_merge_refused_for_pending_required_checks_waits_then_merges() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    // Absent, then queued: the merge is asked again, not refused.
    for check_runs in [
        runs(&[]),
        runs(&[
            ("build and test", "queued", None),
            ("browser-smoke", "completed", Some("success")),
        ]),
    ] {
        refused_direct(&mock);
        refusal_reads(&mock, &REQUIRED, check_runs.clone());
        let step = merge(&delivery, false).await;
        assert!(waits(&step), "{check_runs}: {step:?}");
    }
    // The checks concluded: the next look merges.
    mock.reply(200, vec![], pull(7, json!({})));
    no_queue(&mock);
    mock.reply(
        200,
        vec![],
        json!({"sha": sha('d'), "merged": true, "message": "ok"}),
    );
    let c = done(merge(&delivery, false).await);
    assert_eq!(c.outcome, "merged");
    assert!(
        mock.replies.lock().unwrap().is_empty(),
        "every scripted read was made"
    );
    assert_eq!(git.operations(), ["ref.delete"]);
}

#[tokio::test]
async fn a_merge_refused_for_other_reasons_or_past_its_wait_is_not_mergeable() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    let green = || {
        runs(&[
            ("build and test", "completed", Some("success")),
            ("browser-smoke", "completed", Some("success")),
        ])
    };
    // The required checks passed: the refusal is something else (a review).
    refused_direct(&mock);
    refusal_reads(&mock, &REQUIRED, green());
    assert_eq!(done(merge(&delivery, false).await).outcome, "not_mergeable");
    // A failed required check does not wait either.
    refused_direct(&mock);
    let red = runs(&[
        ("build and test", "completed", Some("failure")),
        ("browser-smoke", "queued", None),
    ]);
    refusal_reads(&mock, &REQUIRED, red);
    assert_eq!(done(merge(&delivery, false).await).outcome, "not_mergeable");
    // Still pending once the merge wait is over: no longer waited for.
    refused_direct(&mock);
    refusal_reads(&mock, &REQUIRED, runs(&[]));
    assert_eq!(done(merge(&delivery, true).await).outcome, "not_mergeable");
    assert!(
        mock.replies.lock().unwrap().is_empty(),
        "every scripted read was made"
    );
    assert!(git.operations().is_empty());
}

#[tokio::test]
async fn an_enqueue_refused_for_pending_required_checks_waits_then_enqueues() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    let refused_enqueue = |mock: &Mock| {
        mock.reply(200, vec![], pull(7, json!({"mergeable_state": "blocked"})));
        mock.reply(200, vec![], queue_look(true, None, None));
        mock.reply(
            200,
            vec![],
            json!({"data": null, "errors": [{"type": "UNPROCESSABLE",
                "message": "Required status check \"build and test\" is expected."}]}),
        );
        mock.reply(200, vec![], pull(7, json!({"mergeable_state": "blocked"})));
    };
    refused_enqueue(&mock);
    refusal_reads(
        &mock,
        &REQUIRED,
        runs(&[("build and test", "queued", None)]),
    );
    let step = merge(&delivery, false).await;
    assert!(waits(&step), "{step:?}");
    // The checks passed and GitHub accepts the enqueue: in the queue.
    mock.reply(200, vec![], pull(7, json!({})));
    mock.reply(200, vec![], queue_look(true, None, None));
    mock.reply(
        200,
        vec![],
        json!({"data": {"enqueuePullRequest": {"mergeQueueEntry": {"state": "QUEUED"}}}}),
    );
    assert!(matches!(merge(&delivery, false).await, Step::Retry(_)));
    // Refused with green required checks: not mergeable.
    refused_enqueue(&mock);
    refusal_reads(
        &mock,
        &REQUIRED,
        runs(&[
            ("build and test", "completed", Some("success")),
            ("browser-smoke", "completed", Some("success")),
        ]),
    );
    assert_eq!(done(merge(&delivery, false).await).outcome, "not_mergeable");
    assert!(
        mock.replies.lock().unwrap().is_empty(),
        "every scripted read was made"
    );
    assert!(git.operations().is_empty());
}
