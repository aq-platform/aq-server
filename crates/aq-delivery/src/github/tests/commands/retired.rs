//! Task 5e6ef613, the 25a7152b case: PR #442 of the task branch was merged at
//! an earlier attempt's head. A new retained result of the same task was
//! refused `no_branch` before dispatch on every run. The finished pull request
//! is now retired. The publication leases on the forge branch's current head,
//! and `pull_request.open` opens a new pull request instead of reusing #442.
use super::*;

fn merged_442() -> Value {
    pull(
        442,
        json!({"state": "closed", "merged": true, "merged_at": "2026-12-06T00:00:00Z",
            "head": {"ref": format!("aq/{TASK}"), "sha": sha('5')}}),
    )
}

#[tokio::test]
async fn a_new_result_on_a_branch_whose_pull_request_merged_publishes_and_opens_a_new_one() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    let result = sha('a');
    // Before: the request frozen with #442 is refused before any push.
    mock.reply(200, vec![], merged_442());
    let old = json!({"command": "branch.publish", "task": TASK.to_string(),
        "pull_request": 442, "expected_old": null, "result_head": result});
    let run = delivery
        .step(
            FrozenCommand::new(Uuid::from_u128(20), "branch.publish", &old),
            &target(),
            0,
        )
        .await
        .expect("a branch.publish request");
    let refused = done(run.step.expect("answered before dispatch"));
    assert_eq!(refused.output, json!({"reason": "no_branch"}));
    assert!(git.operations().is_empty());

    // Now: #442 is retired, and the lease is the forge branch's head.
    mock.reply(200, vec![], merged_442());
    mock.reply(
        200,
        vec![],
        json!([{"ref": task_branch(TASK), "object": {"type": "commit", "sha": sha('5')}}]),
    );
    let retired = delivery
        .retired_pull_request(&target(), (TASK, 442), (&result, None))
        .await
        .expect("the merged pull request of an earlier result is retired");
    assert_eq!(
        (retired.number, retired.lease.as_deref()),
        (442, Some(sha('5').as_str()))
    );
    // The publication pushes the new result over the merged head, under that lease.
    let published = done(
        delivery
            .branch_publish(
                TaskOperation::new(Uuid::from_u128(21), &target(), TASK),
                retired.lease.as_deref(),
                Some(&result),
            )
            .await,
    );
    assert_eq!(
        (published.outcome, published.output),
        ("published", json!({"head": result}))
    );
    let push = git.request(0);
    assert_eq!(push["params"]["expected_old"]["hex"], sha('5'));
    assert_eq!(push["params"]["update"], "replace");

    // Even a request frozen with the stale cached number must skip #442.
    mock.reply(200, vec![], json!([merged_442()]));
    mock.reply(201, vec![], pull(443, json!({})));
    let opened = done(
        delivery
            .pull_request_open(
                &target(),
                TASK,
                OpenPullRequest {
                    title: "Task",
                    body: "Report",
                    known_pr: Some(442),
                    retired: &[442],
                    draft: false,
                },
            )
            .await,
    );
    assert_eq!(
        (opened.outcome, opened.output["number"].clone()),
        ("opened", json!(443))
    );
    let seen = paths(&mock);
    assert_eq!(seen.last().unwrap(), &("POST".into(), "/pulls".into()));
}

#[tokio::test]
async fn an_open_or_unreadable_pull_request_is_not_retired() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    let result = sha('a');
    // Open: the publication moves it to the new head itself.
    mock.reply(
        200,
        vec![],
        pull(
            442,
            json!({"head": {"ref": format!("aq/{TASK}"), "sha": sha('5')}}),
        ),
    );
    assert!(
        delivery
            .retired_pull_request(&target(), (TASK, 442), (&result, None))
            .await
            .is_none()
    );
    // Merged at this exact result: that is its publication.
    mock.reply(
        200,
        vec![],
        pull(
            442,
            json!({"state": "closed", "merged": true, "merged_at": "2026-12-06T00:00:00Z"}),
        ),
    );
    assert!(
        delivery
            .retired_pull_request(&target(), (TASK, 442), (&result, None))
            .await
            .is_none()
    );
    // GitHub does not answer: frozen as before.
    mock.reply(503, vec![], json!({"message": "down"}));
    assert!(
        delivery
            .retired_pull_request(&target(), (TASK, 442), (&result, None))
            .await
            .is_none()
    );
    // Without retired numbers the merged pull request is still the one found.
    mock.reply(200, vec![], json!([merged_442()]));
    mock.reply(200, vec![], merged_442());
    let found = done(
        delivery
            .pull_request_open(
                &target(),
                TASK,
                OpenPullRequest {
                    title: "Task",
                    body: "Report",
                    known_pr: None,
                    retired: &[],
                    draft: false,
                },
            )
            .await,
    );
    assert_eq!(found.pull_request.unwrap().number, 442);
    assert!(git.operations().is_empty());
}

#[tokio::test]
async fn fresh_open_ignores_history_and_recovers_its_operation_even_after_close() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    let operation = Uuid::new_v4();
    let marker = format!("<!-- aq-retained-pr:{operation} -->");
    mock.reply(200, vec![], json!([merged_442()])); // Historical PR, another operation.
    mock.reply(200, vec![], json!([])); // No open PR.
    mock.reply(201, vec![], pull(443, json!({})));
    let pr = delivery
        .forge()
        .open_fresh_or_find(
            operation,
            &target().github,
            (&task_branch(TASK), "main"),
            ("Task", "Result"),
        )
        .await
        .unwrap();
    assert_eq!(pr.number, 443);
    assert!(mock.seen().iter().any(
        |r| r.query.as_deref() == Some(format!("state=open&head=Acme%3Aaq%2F{TASK}").as_str())
    ));
    assert!(
        mock.seen().last().unwrap().body["body"]
            .as_str()
            .unwrap()
            .contains(&marker)
    );
    let closed = pull(443, json!({"body":marker,"state":"closed"}));
    mock.reply(200, vec![], json!([closed.clone(), merged_442()]));
    mock.reply(200, vec![], closed);
    let replay = delivery
        .forge()
        .open_fresh_or_find(
            operation,
            &target().github,
            (&task_branch(TASK), "main"),
            ("Task", "Result"),
        )
        .await
        .unwrap();
    assert_eq!(replay.number, 443);
    assert_eq!(replay.state, crate::PullRequestState::Closed);
    assert_eq!(
        paths(&mock)
            .iter()
            .filter(|(method, _)| method == "POST")
            .count(),
        1
    );
}
