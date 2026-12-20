//! P34 and P36: a task agent's check run opens a draft pull request, delivery
//! marks it ready before it publishes a result, and `pull_request.rerun_checks`
//! reruns the failed workflow runs of the pull request's head.
use super::*;

fn workflow_runs(runs: &[(u64, &str, Option<&str>)]) -> Value {
    let runs: Vec<Value> = runs
        .iter()
        .map(|(id, status, conclusion)| {
            json!({"id": id, "head_sha": sha('a'), "status": status, "conclusion": conclusion})
        })
        .collect();
    json!({"total_count": runs.len(), "workflow_runs": runs})
}

#[tokio::test]
async fn a_check_run_opens_a_draft_pull_request() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    mock.reply(200, vec![], json!([]));
    mock.reply(201, vec![], pull(8, json!({"draft": true})));
    let request = OpenPullRequest {
        title: "Task",
        body: "Report",
        known_pr: None,
        retired: &[],
        draft: true,
    };
    let c = done(delivery.pull_request_open(&target(), TASK, request).await);
    assert_eq!(
        (c.outcome, c.output["number"].clone()),
        ("opened", json!(8))
    );
    assert_eq!(
        mock.seen().last().unwrap().body,
        json!({"title": "Task", "head": format!("aq/{TASK}"), "base": "main", "body": "Report", "draft": true})
    );
}

#[tokio::test]
async fn a_draft_is_marked_ready_and_a_ready_pull_request_is_left_alone() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    mock.reply(
        200,
        vec![],
        pull(8, json!({"draft": true, "node_id": "PR_8"})),
    );
    mock.reply(
        200,
        vec![],
        json!({"data": {"markPullRequestReadyForReview": {"pullRequest": {"isDraft": false}}}}),
    );
    delivery
        .forge()
        .ready_for_review(&target().github, 8)
        .await
        .unwrap();
    let graphql = mock.seen().last().unwrap().body.clone();
    assert_eq!(graphql["variables"], json!({"id": "PR_8"}));
    assert!(
        graphql["query"]
            .as_str()
            .unwrap()
            .contains("markPullRequestReadyForReview")
    );
    let before = mock.seen().len();
    mock.reply(
        200,
        vec![],
        pull(8, json!({"draft": false, "node_id": "PR_8"})),
    );
    delivery
        .forge()
        .ready_for_review(&target().github, 8)
        .await
        .unwrap();
    assert_eq!(
        mock.seen().len(),
        before + 1,
        "only the pull request is read"
    );
}

#[tokio::test]
async fn rerun_checks_reruns_only_the_failed_runs_of_the_head() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    mock.reply(200, vec![], pull(7, json!({})));
    mock.reply(
        200,
        vec![],
        workflow_runs(&[
            (11, "completed", Some("failure")),
            (12, "completed", Some("success")),
            (13, "in_progress", None),
            (14, "completed", Some("timed_out")),
        ]),
    );
    mock.reply(201, vec![], json!({}));
    mock.reply(201, vec![], json!({}));
    let c = done(delivery.rerun_checks(&target(), 7).await);
    assert_eq!((c.outcome, c.output.clone()), ("requested", json!({})));
    let seen = c.pull_request.unwrap();
    assert_eq!(
        (seen.checks_state, seen.checks_head.as_deref()),
        ("pending", Some(sha('a').as_str()))
    );
    let posts: Vec<_> = paths(&mock)
        .into_iter()
        .filter(|(method, _)| method == "POST")
        .map(|(_, path)| path)
        .collect();
    assert_eq!(
        posts,
        [
            "/actions/runs/11/rerun-failed-jobs",
            "/actions/runs/14/rerun-failed-jobs"
        ]
    );
    let runs = mock
        .seen()
        .iter()
        .find(|s| s.path.ends_with("/actions/runs"))
        .unwrap()
        .query
        .clone();
    assert_eq!(
        runs.as_deref(),
        Some(format!("head_sha={}&per_page=100", sha('a')).as_str())
    );
}

#[tokio::test]
async fn rerun_checks_answers_nothing_to_rerun_and_refuses_without_an_open_pull_request() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    mock.reply(200, vec![], pull(7, json!({})));
    mock.reply(
        200,
        vec![],
        workflow_runs(&[(12, "completed", Some("success"))]),
    );
    let c = done(delivery.rerun_checks(&target(), 7).await);
    assert_eq!(
        (c.outcome, c.pull_request.is_none()),
        ("nothing_to_rerun", true)
    );
    mock.reply(200, vec![], pull(7, json!({"state": "closed"})));
    let c = done(delivery.rerun_checks(&target(), 7).await);
    assert_eq!(
        (c.outcome, c.output),
        ("refused", json!({"reason": "no_pull_request"}))
    );
    assert!(paths(&mock).iter().all(|(method, _)| method == "GET"));
}
