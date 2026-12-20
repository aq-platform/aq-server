//! Pull-request operations against the scripted GitHub stand-in.
use super::*;
use crate::policy::{
    BranchDeletion, ChecksState, GitHubAdapter, GitHubRepository, MergeMethod, MergeOutcome,
    MergeRefusal, Mergeability, PullRequestState, QueueWait,
};

fn head() -> String {
    "a".repeat(40)
}
fn moved() -> String {
    "b".repeat(40)
}
fn repo() -> GitHubRepository {
    GitHubRepository {
        owner: "Acme".into(),
        name: "widgets".into(),
    }
}
fn pull(number: u64, extra: Value) -> Value {
    let mut v = json!({
        "number": number,
        "html_url": format!("https://github.com/Acme/widgets/pull/{number}"),
        "state": "open",
        "merged": false,
        "merged_at": null,
        "mergeable": true,
        "mergeable_state": "clean",
        "head": {"ref": "aq/task-1", "sha": head()},
        "base": {"ref": "main", "sha": "c".repeat(40)},
    });
    for (k, val) in extra.as_object().unwrap() {
        v[k] = val.clone();
    }
    v
}
/// The App with a scripted installation token for `Acme/widgets`.
async fn ready() -> (GitHubApp, Mock) {
    let (app, mock) = app().await;
    mock.token("ghs_pulls", Utc::now() + Span::hours(1));
    (app, mock)
}
fn requests(mock: &Mock) -> Vec<(String, String)> {
    mock.seen()
        .iter()
        .skip(1)
        .map(|s| (s.method.clone(), s.path.clone()))
        .collect()
}
fn graphql() -> (String, String) {
    ("POST".into(), "/api/graphql".into())
}
fn req(method: &str, rest: &str) -> (String, String) {
    (method.into(), format!("/api/v3/repos/Acme/widgets{rest}"))
}
fn runs(runs: &[(&str, &str, Option<&str>)]) -> Value {
    let runs: Vec<Value> = runs
        .iter()
        .map(|(name, status, conclusion)| {
            json!({"name": name, "status": status, "conclusion": conclusion})
        })
        .collect();
    json!({"total_count": runs.len(), "check_runs": runs})
}
fn statuses(statuses: &[(&str, &str)]) -> Value {
    let statuses: Vec<Value> = statuses
        .iter()
        .map(|(context, state)| json!({"context": context, "state": state}))
        .collect();
    json!({"state": "pending", "total_count": statuses.len(), "statuses": statuses})
}

#[tokio::test]
async fn draft_lookup_uses_the_live_open_prs_for_the_task_branch() {
    let (app, mock) = ready().await;
    mock.reply(
        200,
        vec![],
        json!([pull(
            7,
            json!({"draft": true,
        "mergeable": null, "mergeable_state": "unknown"})
        )]),
    );
    mock.reply(200, vec![], json!([pull(7, json!({"draft": false}))]));
    mock.reply(200, vec![], json!([pull(7, json!({}))]));
    let branch = "refs/heads/aq/task-1";
    assert!(app.branch_has_draft(&repo(), branch).await.unwrap());
    assert!(!app.branch_has_draft(&repo(), branch).await.unwrap());
    assert!(matches!(
        app.branch_has_draft(&repo(), branch).await,
        Err(GitHubApiError::Protocol(_))
    ));
    assert_eq!(
        mock.seen()[1].query.as_deref(),
        Some("state=open&head=Acme%3Aaq%2Ftask-1&per_page=100&page=1")
    );
    assert_eq!(
        requests(&mock),
        [
            req("GET", "/pulls"),
            req("GET", "/pulls"),
            req("GET", "/pulls")
        ]
    );
}

#[tokio::test]
async fn open_or_find_returns_the_open_pull_request_for_the_head() {
    let (app, mock) = ready().await;
    mock.reply(200, vec![], json!([pull(7, json!({}))]));
    mock.reply(200, vec![], pull(7, json!({})));
    let pr = app
        .open_or_find(&repo(), "refs/heads/aq/task-1", "main", "Task 1", "body")
        .await
        .unwrap();
    assert_eq!(
        (pr.number, pr.url.as_str(), pr.head_sha, pr.state),
        (
            7,
            "https://github.com/Acme/widgets/pull/7",
            head(),
            PullRequestState::Open
        )
    );
    assert_eq!(
        requests(&mock),
        [req("GET", "/pulls"), req("GET", "/pulls/7")]
    );
    let seen = mock.seen();
    assert_eq!(
        seen[1].query.as_deref(),
        Some("state=all&head=Acme%3Aaq%2Ftask-1&base=main")
    );
    assert_eq!(seen[1].headers["authorization"], "Bearer ghs_pulls");
}

#[tokio::test]
async fn a_closed_task_pr_is_reconciled_without_creating_a_replacement() {
    for (merged, expected) in [
        (false, PullRequestState::Closed),
        (true, PullRequestState::Merged),
    ] {
        let (app, mock) = ready().await;
        mock.reply(200, vec![], json!([pull(7, json!({"state": "closed"}))]));
        mock.reply(
            200,
            vec![],
            pull(7, json!({"state": "closed", "merged": merged})),
        );
        let pr = app
            .open_or_find(&repo(), "aq/task-1", "main", "Task 1", "Report")
            .await
            .unwrap();
        assert_eq!((pr.number, pr.state), (7, expected));
        assert_eq!(
            requests(&mock),
            [req("GET", "/pulls"), req("GET", "/pulls/7")]
        );
    }
}

/// Task d5ea8d9f: the task branch's merged pull request, found by reads only;
/// a closed unmerged one beside it is not the delivery.
#[tokio::test]
async fn the_merged_task_pull_request_is_found_by_reads_only() {
    let (app, mock) = ready().await;
    let merged = |n| {
        json!({"state": "closed", "merged": true, "merge_commit_sha": "e".repeat(40),
        "head": {"ref": "aq/task-1", "sha": moved()}, "number": n,
        "html_url": format!("https://github.com/Acme/widgets/pull/{n}")})
    };
    mock.reply(
        200,
        vec![],
        json!([pull(6, json!({"state": "closed"})), pull(32, merged(32))]),
    );
    mock.reply(200, vec![], pull(6, json!({"state": "closed"})));
    mock.reply(200, vec![], pull(32, merged(32)));
    let found = app
        .merged_task_pull_request(&repo(), "refs/heads/aq/task-1", "main")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (found.pull_request.number, found.pull_request.state),
        (32, PullRequestState::Merged)
    );
    assert_eq!(
        (found.head_branch.as_str(), found.pull_request.head_sha),
        ("aq/task-1", moved())
    );
    assert_eq!(found.merge_sha, Some("e".repeat(40)));
    assert_eq!(
        requests(&mock),
        [
            req("GET", "/pulls"),
            req("GET", "/pulls/6"),
            req("GET", "/pulls/32")
        ]
    );
    assert_eq!(
        mock.seen()[1].query.as_deref(),
        Some("state=closed&head=Acme%3Aaq%2Ftask-1&base=main")
    );

    // None merged; two merged pull requests of one task branch are refused.
    let (app, mock) = ready().await;
    mock.reply(200, vec![], json!([]));
    let none = app
        .merged_task_pull_request(&repo(), "aq/task-1", "main")
        .await;
    assert!(none.unwrap().is_none());
    let (app, mock2) = ready().await;
    mock2.reply(
        200,
        vec![],
        json!([pull(31, merged(31)), pull(32, merged(32))]),
    );
    mock2.reply(200, vec![], pull(31, merged(31)));
    mock2.reply(200, vec![], pull(32, merged(32)));
    let two = app
        .merged_task_pull_request(&repo(), "aq/task-1", "main")
        .await;
    assert_eq!(two.unwrap_err().code(), "github_protocol");
    drop(mock);
}

#[tokio::test]
async fn a_numbered_delivery_pr_preserves_merge_metadata_and_requires_both_repositories() {
    let (app, mock) = ready().await;
    let recovery = |head_repo: &str, base_repo: &str| {
        pull(
            555,
            json!({
                "state": "closed", "merged": true, "merge_commit_sha": "e".repeat(40),
                "head": {"ref": "recover/d1bdd28e", "sha": moved(), "repo": {"full_name": head_repo}},
                "base": {"ref": "main", "sha": "c".repeat(40), "repo": {"full_name": base_repo}}
            }),
        )
    };
    mock.reply(200, vec![], recovery("acme/widgets", "Acme/widgets"));
    let pr = app
        .delivery_pull_request(&repo(), 555)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pr.pull_request.state, PullRequestState::Merged);
    assert_eq!(pr.pull_request.number, 555);
    assert_eq!(pr.head_branch, "recover/d1bdd28e");
    assert_eq!(pr.merge_sha, Some("e".repeat(40)));
    mock.reply(200, vec![], recovery("fork/widgets", "Acme/widgets"));
    assert!(
        app.delivery_pull_request(&repo(), 555)
            .await
            .unwrap()
            .is_none()
    );
    mock.reply(200, vec![], recovery("Acme/widgets", "Acme/other"));
    assert!(
        app.delivery_pull_request(&repo(), 555)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(requests(&mock), vec![req("GET", "/pulls/555"); 3]);
}

/// Task 27bbf312: the merged pull requests that carry a commit, from any
/// branch; one into another base and an unmerged one are not integrations.
#[tokio::test]
async fn commit_pull_requests_lists_merged_integrations_of_any_branch() {
    let (app, mock) = ready().await;
    let sha = "4".repeat(40);
    let carried = |n: u64, branch: &str, base: &str, merged: bool| {
        pull(
            n,
            json!({"state": "closed", "merged": merged, "merge_commit_sha": "e".repeat(40),
            "head": {"ref": branch, "sha": moved(), "repo": {"full_name": "acme/widgets"}},
            "base": {"ref": base, "sha": "c".repeat(40), "repo": {"full_name": "Acme/widgets"}}}),
        )
    };
    mock.reply(
        200,
        vec![],
        json!([
            carried(438, "verify/449148a", "main", true),
            carried(9, "verify/449148a", "release", true),
            carried(10, "aq/task-2", "main", false)
        ]),
    );
    mock.reply(200, vec![], carried(438, "verify/449148a", "main", true));
    mock.reply(200, vec![], carried(10, "aq/task-2", "main", false));
    let found = app
        .commit_pull_requests(&repo(), &sha, "refs/heads/main")
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(
        (found[0].pull_request.number, found[0].head_branch.as_str()),
        (438, "verify/449148a")
    );
    assert_eq!(found[0].head_repository.as_deref(), Some("acme/widgets"));
    assert_eq!(found[0].merge_sha, Some("e".repeat(40)));
    assert_eq!(
        requests(&mock),
        [
            req("GET", &format!("/commits/{sha}/pulls")),
            req("GET", "/pulls/438"),
            req("GET", "/pulls/10")
        ]
    );

    // GitHub does not know the commit: no integration, not an error.
    let (app, mock) = ready().await;
    mock.reply(404, vec![], json!({"message": "Not Found"}));
    assert!(
        app.commit_pull_requests(&repo(), &sha, "main")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        app.commit_pull_requests(&repo(), "not-a-sha", "main")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn base_protection_counts_classic_protection_and_rulesets() {
    for (rules, branch, protected, required) in [
        (
            json!([]),
            json!({"name": "main", "protected": false}),
            false,
            vec![],
        ),
        (
            json!([]),
            json!({"name": "main", "protected": true, "protection": {
                "required_status_checks": {"contexts": ["tests"]}}}),
            true,
            vec!["tests"],
        ),
        (
            json!([{"type": "required_status_checks", "ruleset_id": 1, "parameters":
                {"required_status_checks": [{"context": "ci", "integration_id": 1}]}}]),
            json!({"name": "main", "protected": false}),
            true,
            vec!["ci"],
        ),
    ] {
        let (app, mock) = ready().await;
        mock.reply(200, vec![], rules);
        mock.reply(200, vec![], branch);
        let seen = app.base_protection(&repo(), "main").await.unwrap();
        assert_eq!(
            (seen.protected, seen.required_checks),
            (
                protected,
                required.iter().map(|s| s.to_string()).collect::<Vec<_>>()
            )
        );
        assert_eq!(
            requests(&mock),
            [
                req("GET", "/rules/branches/main"),
                req("GET", "/branches/main")
            ]
        );
    }
}

#[tokio::test]
async fn open_or_find_opens_a_pull_request_when_none_is_open() {
    let (app, mock) = ready().await;
    mock.reply(200, vec![], json!([]));
    mock.reply(201, vec![], pull(8, json!({})));
    let pr = app
        .open_or_find(&repo(), "aq/task-1", "main", "Task 1", "Report")
        .await
        .unwrap();
    assert_eq!(pr.number, 8);
    assert_eq!(
        requests(&mock),
        [req("GET", "/pulls"), req("POST", "/pulls")]
    );
    assert_eq!(
        mock.seen()[2].body,
        json!({"title": "Task 1", "head": "aq/task-1", "base": "main", "body": "Report"})
    );
}

#[tokio::test]
async fn open_or_find_refusals_are_typed_and_do_not_repeat_the_post() {
    let (app, mock) = ready().await;
    assert_invalid_open(&app, &mock).await;
    mock.reply(200, vec![], json!([]));
    mock.reply(
        422,
        vec![],
        json!({"message": "Validation Failed", "errors": [{"message": "No commits between main and aq/task-1"}]}),
    );
    mock.reply(200, vec![], json!([]));
    let err = app
        .open_or_find(&repo(), "aq/task-1", "main", "Task 1", "")
        .await
        .unwrap_err();
    assert_eq!(
        err,
        GitHubApiError::Invalid {
            message: "Validation Failed; No commits between main and aq/task-1".into()
        }
    );
    assert_eq!(
        requests(&mock),
        [
            req("GET", "/pulls"),
            req("POST", "/pulls"),
            req("GET", "/pulls")
        ]
    );
}

#[tokio::test]
async fn open_or_find_recovers_a_pull_request_created_between_lookup_and_post() {
    let (app, mock) = ready().await;
    mock.reply(200, vec![], json!([]));
    mock.reply(422, vec![], json!({"message": "Validation Failed"}));
    mock.reply(200, vec![], json!([pull(8, json!({}))]));
    mock.reply(200, vec![], pull(8, json!({})));
    let pr = app
        .open_or_find(&repo(), "aq/task-1", "main", "Task 1", "Report")
        .await
        .unwrap();
    assert_eq!(pr.number, 8);
    assert_eq!(
        requests(&mock),
        [
            req("GET", "/pulls"),
            req("POST", "/pulls"),
            req("GET", "/pulls"),
            req("GET", "/pulls/8")
        ]
    );
}

#[tokio::test]
async fn close_patches_the_pull_request_state() {
    let (app, mock) = ready().await;
    mock.reply(200, vec![], pull(7, json!({"state": "closed"})));
    let pr = app.close(&repo(), 7).await.unwrap();
    assert_eq!(
        (pr.state, requests(&mock), &mock.seen()[1].body),
        (
            PullRequestState::Closed,
            vec![req("PATCH", "/pulls/7")],
            &json!({"state":"closed"})
        )
    );
    assert_eq!(
        app.close(&repo(), 0).await.unwrap_err().code(),
        "github_invalid_input"
    );
}

#[tokio::test]
async fn delete_branch_treats_a_missing_branch_as_success() {
    let (app, mock) = ready().await;
    mock.reply(204, vec![], Value::Null);
    mock.reply(404, vec![], json!({"message": "Not Found"}));
    mock.reply(422, vec![], json!({"message": "Reference does not exist"}));
    mock.reply(
        422,
        vec![],
        json!({"message": "Cannot delete protected branch"}),
    );
    let delete = async || app.delete_branch(&repo(), "refs/heads/aq/task-1").await;
    for expected in [
        BranchDeletion::Deleted,
        BranchDeletion::AlreadyAbsent,
        BranchDeletion::AlreadyAbsent,
    ] {
        assert_eq!(delete().await.unwrap(), expected);
    }
    assert_eq!(
        delete().await.unwrap_err(),
        GitHubApiError::Invalid {
            message: "Cannot delete protected branch".into()
        }
    );
    let expected = req("DELETE", "/git/refs/heads/aq/task-1");
    assert_eq!(requests(&mock), vec![expected; 4]);
}

#[tokio::test]
async fn operations_refuse_an_invalid_repository_without_calls() {
    let (app, mock) = app().await;
    let bad = GitHubRepository {
        owner: "Acme".into(),
        name: "../x".into(),
    };
    assert_eq!(
        app.pull_request(&bad, 7).await.unwrap_err().code(),
        "github_invalid_input"
    );
    assert_eq!(
        app.delete_branch(&bad, "aq/x").await.unwrap_err().code(),
        "github_invalid_input"
    );
    assert!(mock.seen().is_empty());
}

async fn assert_invalid_open(app: &GitHubApp, mock: &Mock) {
    for (head, base, title) in [
        ("aq/../x", "main", "t"),
        ("aq/task%2f", "main", "t"),
        ("aq/task-1", "refs/tags/v1", "t"),
        ("aq/task-1", "main", " "),
    ] {
        let err = app
            .open_or_find(&repo(), head, base, title, "")
            .await
            .unwrap_err();
        assert_eq!(
            err.code(),
            "github_invalid_input",
            "{head} {base} {title:?}"
        );
    }
    assert!(mock.seen().is_empty(), "invalid input makes no call");
}

mod checks;
mod enqueue;
mod merges;

/// `pull_request.dequeue`: a queued pull request is taken out by its node ID;
/// one without a queue entry is left alone; an App without the permission is
/// refused with GitHub's answer and nothing else is sent.
#[tokio::test]
async fn dequeue_removes_only_a_queued_pull_request() {
    let entry = |state: Option<&str>, merged: bool| {
        json!({"data": {"repository": {"pullRequest": {"id": "PR_615", "merged": merged,
            "mergeQueueEntry": state.map(|s| json!({"state": s}))}}}})
    };
    let (app, mock) = ready().await;
    mock.reply(200, vec![], entry(Some("AWAITING_CHECKS"), false));
    mock.reply(
        200,
        vec![],
        json!({"data": {"dequeuePullRequest": {"mergeQueueEntry": {"state": "AWAITING_CHECKS"}}}}),
    );
    assert!(app.dequeue(&repo(), 615).await.unwrap());
    assert_eq!(requests(&mock), [graphql(), graphql()]);
    let bodies: Vec<Value> = mock.seen().iter().skip(1).map(|s| s.body.clone()).collect();
    assert_eq!(
        bodies[0]["variables"],
        json!({"owner": "Acme", "name": "widgets", "number": 615})
    );
    assert!(
        bodies[1]["query"]
            .as_str()
            .unwrap()
            .contains("dequeuePullRequest(input:{id:$id})")
    );
    assert_eq!(bodies[1]["variables"], json!({"id": "PR_615"}));
    assert_eq!(mock.seen()[1].headers["authorization"], "Bearer ghs_pulls");

    let (app, mock) = ready().await;
    mock.reply(200, vec![], entry(None, false));
    assert!(!app.dequeue(&repo(), 615).await.unwrap());
    assert_eq!(requests(&mock), [graphql()]);

    let (app, mock) = ready().await;
    mock.reply(200, vec![], entry(None, true));
    assert!(matches!(
        app.dequeue(&repo(), 615).await,
        Err(GitHubApiError::Invalid { message }) if message.contains("already merged")
    ));
    assert_eq!(requests(&mock), [graphql()]);

    let (app, mock) = ready().await;
    mock.reply(200, vec![], entry(Some("QUEUED"), false));
    mock.reply(
        200,
        vec![],
        json!({"data": null, "errors": [{"type": "FORBIDDEN",
            "message": "Resource not accessible by integration"}]}),
    );
    let error = app.dequeue(&repo(), 615).await.unwrap_err();
    assert!(
        matches!(error, GitHubApiError::Status { status: 403, .. }),
        "{error:?}"
    );
    assert_eq!(requests(&mock), [graphql(), graphql()]);

    let (app, mock) = ready().await;
    mock.reply(
        200,
        vec![],
        json!({"data": {"repository": {"pullRequest": null}}}),
    );
    assert_eq!(
        app.dequeue(&repo(), 615).await.unwrap_err(),
        GitHubApiError::NotFound
    );
}

#[tokio::test]
async fn enqueue_pins_the_head_in_the_github_mutation() {
    let head = "a".repeat(40);
    let entry = json!({"headCommit": {"oid": head}});
    let look = |queue_enabled, queued| {
        json!({"data": {"repository": {"pullRequest": {"id": "PR_615", "state": "OPEN",
            "isDraft": false, "isMergeQueueEnabled": queue_enabled, "headRefOid": head,
            "baseRefName":"main", "baseRef":live_base(),
            "mergeQueueEntry": queued, "timelineItems": {"nodes": []}}}}})
    };
    let (app, mock) = ready().await;
    mock.reply(200, vec![], look(true, Value::Null));
    mock.reply(
        200,
        vec![],
        json!({"data": {"enqueuePullRequest": {"mergeQueueEntry": entry}}}),
    );
    assert!(app.enqueue(&repo(), 615, &head).await.unwrap());
    assert_eq!(requests(&mock), [graphql(), graphql()]);
    let mutation = mock.seen()[2].body.clone();
    assert!(
        mutation["query"]
            .as_str()
            .unwrap()
            .contains("expectedHeadOid:$head")
    );
    assert_eq!(mutation["variables"], json!({"id": "PR_615", "head": head}));

    let (app, mock) = ready().await;
    mock.reply(200, vec![], look(true, entry));
    assert!(!app.enqueue(&repo(), 615, &head).await.unwrap());
    assert_eq!(requests(&mock), [graphql()]);

    let (app, mock) = ready().await;
    mock.reply(200, vec![], look(true, Value::Null));
    let error = app
        .enqueue(&repo(), 615, &"b".repeat(40))
        .await
        .unwrap_err();
    assert!(
        matches!(error, GitHubApiError::Invalid { message } if message.contains("head changed"))
    );
    assert_eq!(requests(&mock), [graphql()]);

    let (app, mock) = ready().await;
    mock.reply(200, vec![], look(true, Value::Null));
    mock.reply(
        200,
        vec![],
        json!({"data": null, "errors": [{"message": "Head commit changed"}]}),
    );
    assert!(app.enqueue(&repo(), 615, &head).await.is_err());
    assert_eq!(requests(&mock), [graphql(), graphql()]);

    let (app, mock) = ready().await;
    mock.reply(200, vec![], look(false, Value::Null));
    assert!(app.enqueue(&repo(), 615, &head).await.is_err());
    assert_eq!(requests(&mock), [graphql()]);
}

#[tokio::test]
async fn enqueue_refuses_draft_closed_and_merged_before_mutation() {
    for (state, draft) in [("OPEN", true), ("CLOSED", false), ("MERGED", false)] {
        let head = "a".repeat(40);
        let (app, mock) = ready().await;
        mock.reply(
            200,
            vec![],
            json!({"data": {"repository": {"pullRequest": {
                "id": "PR_615", "state": state, "isDraft": draft,
                "isMergeQueueEnabled": true, "headRefOid": head,
                "mergeQueueEntry": null, "timelineItems": {"nodes": []}
            }}}}),
        );
        let error = app.enqueue(&repo(), 615, &head).await.unwrap_err();
        if draft {
            assert_eq!(error, GitHubApiError::PullRequestDraft);
            assert_eq!(error.code(), "pull_request_draft");
        } else {
            assert!(matches!(error, GitHubApiError::Invalid { .. }));
        }
        assert_eq!(requests(&mock), [graphql()], "no mutation for {state}");
        assert!(
            mock.seen()[1].body["query"]
                .as_str()
                .unwrap()
                .contains("isDraft")
        );
    }
}

#[tokio::test]
async fn enqueue_types_lookup_and_mutation_permission_refusals() {
    for at_mutation in [false, true] {
        for http in [false, true] {
            let head = "a".repeat(40);
            let (app, mock) = ready().await;
            if at_mutation {
                mock.reply(
                    200,
                    vec![],
                    json!({"data": {"repository": {"pullRequest": {
                        "id": "PR_615", "state": "OPEN", "isDraft": false,
                        "isMergeQueueEnabled": true, "headRefOid": head,
                        "baseRefName":"main", "baseRef":live_base(),
                        "mergeQueueEntry": null, "timelineItems": {"nodes": []}
                    }}}}),
                );
            }
            mock.reply(
                if http { 403 } else { 200 },
                vec![],
                if http {
                    json!({"message": "Resource not accessible by integration"})
                } else {
                    json!({"data": null, "errors": [{"type": "FORBIDDEN",
                    "message": "Resource not accessible by integration"}]})
                },
            );
            let error = app.enqueue(&repo(), 615, &head).await.unwrap_err();
            assert_eq!(error, GitHubApiError::AppPermissionMissing);
            assert_eq!(error.code(), "app_permission_missing");
            assert_eq!(requests(&mock).len(), if at_mutation { 2 } else { 1 });
        }
    }
}
pub(super) mod private;
