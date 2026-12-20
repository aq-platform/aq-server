//! Explicit enqueue readback and replay with GitHub's nullable/group headCommit.
use super::*;

fn look(head: &str, entry: Value) -> Value {
    json!({"data": {"repository": {"pullRequest": {
        "id": "PR_615", "state": "OPEN", "isDraft": false,
        "isMergeQueueEnabled": true, "headRefOid": head,
        "baseRefName":"main", "baseRef":live_base(),
        "mergeQueueEntry": entry, "timelineItems": {"nodes": []}
    }}}})
}
fn entry(group: bool) -> Value {
    json!({"state": "QUEUED", "position": 1,
        "headCommit": group.then(|| json!({"oid": moved()}))})
}
fn answer(entry: Value) -> Value {
    json!({"data": {"enqueuePullRequest": {"mergeQueueEntry": entry}}})
}

#[tokio::test]
async fn null_enqueue_head_reconciles_and_group_head_replay_does_not_mutate() {
    let (app, mock) = ready().await;
    mock.reply(200, vec![], look(&head(), Value::Null));
    mock.reply(200, vec![], answer(entry(false)));
    mock.reply(200, vec![], look(&head(), entry(false)));
    mock.reply(200, vec![], pull(615, json!({"draft": false})));
    assert!(app.enqueue(&repo(), 615, &head()).await.unwrap());
    for group in [false, true] {
        mock.reply(200, vec![], look(&head(), entry(group)));
        mock.reply(200, vec![], pull(615, json!({"draft": false})));
        assert!(!app.enqueue(&repo(), 615, &head()).await.unwrap());
    }
    assert_eq!(
        requests(&mock),
        [
            graphql(),
            graphql(),
            graphql(),
            req("GET", "/pulls/615"),
            graphql(),
            req("GET", "/pulls/615"),
            graphql(),
            req("GET", "/pulls/615")
        ]
    );
}

#[tokio::test]
async fn lost_enqueue_response_replays_existing_entry_without_second_mutation() {
    let (app, mock) = ready().await;
    mock.reply(200, vec![], look(&head(), Value::Null));
    mock.reply(502, vec![], json!({"message": "response lost"}));
    assert!(app.enqueue(&repo(), 615, &head()).await.is_err());
    mock.reply(200, vec![], look(&head(), entry(false)));
    mock.reply(200, vec![], pull(615, json!({"draft": false})));
    assert!(!app.enqueue(&repo(), 615, &head()).await.unwrap());
    assert_eq!(
        requests(&mock),
        [graphql(), graphql(), graphql(), req("GET", "/pulls/615")]
    );
}

#[tokio::test]
async fn incomplete_proof_is_recoverable_and_existing_entry_never_mutates() {
    for evidence in [
        pull(615, json!({})),               // No independent draft state.
        pull(616, json!({"draft": false})), // Unrelated PR.
        json!({}),                          // Incomplete response.
    ] {
        let (app, mock) = ready().await;
        mock.reply(200, vec![], look(&head(), Value::Null));
        mock.reply(200, vec![], answer(entry(false)));
        mock.reply(200, vec![], look(&head(), entry(false)));
        mock.reply(200, vec![], evidence.clone());
        assert!(matches!(
            app.enqueue(&repo(), 615, &head()).await,
            Err(GitHubApiError::Protocol(_))
        ));
        mock.reply(200, vec![], look(&head(), entry(true)));
        mock.reply(200, vec![], evidence);
        assert!(matches!(
            app.enqueue(&repo(), 615, &head()).await,
            Err(GitHubApiError::Protocol(_))
        ));
        mock.reply(200, vec![], look(&head(), entry(true)));
        mock.reply(200, vec![], pull(615, json!({"draft": false})));
        assert!(!app.enqueue(&repo(), 615, &head()).await.unwrap());
        assert_eq!(
            mock.seen()
                .iter()
                .filter(|r| r.body["query"]
                    .as_str()
                    .is_some_and(|q| q.contains("enqueuePullRequest")))
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn readback_refuses_changed_head_missing_entry_and_permissions() {
    for (snapshot, rest, expected) in [
        (look(&moved(), entry(false)), None, "github_invalid"),
        (look(&head(), Value::Null), None, "github_protocol"),
        (
            look(&head(), entry(true)),
            Some((
                200,
                pull(
                    615,
                    json!({"draft": false, "head": {"ref": "aq/task-1", "sha": moved()}}),
                ),
            )),
            "github_invalid",
        ),
        (
            look(&head(), entry(false)),
            Some((
                403,
                json!({"message": "Resource not accessible by integration"}),
            )),
            "app_permission_missing",
        ),
    ] {
        let (app, mock) = ready().await;
        mock.reply(200, vec![], look(&head(), Value::Null));
        mock.reply(200, vec![], answer(entry(false)));
        mock.reply(200, vec![], snapshot);
        if let Some((status, rest)) = rest {
            mock.reply(status, vec![], rest);
        }
        let error = app.enqueue(&repo(), 615, &head()).await.unwrap_err();
        match expected {
            "github_invalid" => {
                assert!(matches!(error, GitHubApiError::Invalid { .. }), "{error:?}")
            }
            "github_protocol" => assert!(matches!(error, GitHubApiError::Protocol(_)), "{error:?}"),
            _ => assert_eq!(error, GitHubApiError::AppPermissionMissing),
        }
    }
}

#[tokio::test]
async fn existing_entry_with_changed_head_never_enqueues() {
    for group in [false, true] {
        let (app, mock) = ready().await;
        mock.reply(200, vec![], look(&moved(), entry(group)));
        assert!(matches!(
            app.enqueue(&repo(), 615, &head()).await,
            Err(GitHubApiError::Invalid { .. })
        ));
        assert_eq!(requests(&mock), [graphql()]);

        let (app, mock) = ready().await;
        mock.reply(200, vec![], look(&head(), entry(group)));
        mock.reply(
            200,
            vec![],
            pull(
                615,
                json!({"draft": false,
            "head": {"ref": "aq/task-1", "sha": moved()}}),
            ),
        );
        assert!(matches!(
            app.enqueue(&repo(), 615, &head()).await,
            Err(GitHubApiError::Invalid { .. })
        ));
        assert_eq!(requests(&mock), [graphql(), req("GET", "/pulls/615")]);
    }
}

#[tokio::test]
async fn independent_readback_preserves_draft_and_closed_refusals() {
    for (state, draft) in [("open", true), ("closed", false)] {
        let (app, mock) = ready().await;
        mock.reply(200, vec![], look(&head(), entry(false)));
        mock.reply(
            200,
            vec![],
            pull(615, json!({"draft": draft, "state": state})),
        );
        let error = app.enqueue(&repo(), 615, &head()).await.unwrap_err();
        if draft {
            assert_eq!(error, GitHubApiError::PullRequestDraft);
        } else {
            assert!(matches!(error, GitHubApiError::Invalid { .. }));
        }
        assert_eq!(requests(&mock), [graphql(), req("GET", "/pulls/615")]);
    }
}

#[tokio::test]
async fn held_queue_membership_requires_live_entry_on_same_open_pr_head_and_base() {
    let (app, mock) = ready().await;
    mock.reply(200, vec![], pull(615, json!({"draft": false})));
    let rest = app.pull_request(&repo(), 615).await.unwrap();
    for (sha, base, state, entry, expected) in [
        (head(), "main", "OPEN", entry(false), Some(1)),
        (head(), "main", "OPEN", entry(true), Some(1)),
        (moved(), "main", "OPEN", entry(true), None),
        (head(), "other", "OPEN", entry(false), None),
        (head(), "main", "MERGED", entry(false), None),
        (head(), "main", "OPEN", Value::Null, None),
    ] {
        let mut response = look(&sha, entry);
        let pr = &mut response["data"]["repository"]["pullRequest"];
        pr["baseRefName"] = json!(base);
        pr["state"] = json!(state);
        mock.reply(200, vec![], response);
        let member = app.queue_membership(&repo(), &rest).await.unwrap();
        assert_eq!(member.is_some(), expected.is_some());
        assert_eq!(member.and_then(|m| m.position), expected);
    }
    assert!(mock.seen().iter().all(|req| {
        !req.body["query"]
            .as_str()
            .is_some_and(|q| q.contains("mutation"))
    }));
}
