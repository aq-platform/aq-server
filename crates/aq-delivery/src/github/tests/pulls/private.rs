use super::*;

async fn dotcom() -> (GitHubApp, Mock) {
    let (mut app, mock) = ready().await;
    app.client.dotcom = true;
    (app, mock)
}

fn plan() -> Value {
    json!({
        "message":"Upgrade to GitHub Pro or make this repository public to enable this feature.",
        "documentation_url":"https://docs.github.com/rest/repos/rules#get-rules-for-a-branch",
        "status":"403"
    })
}

fn private() -> Value {
    json!({"full_name":"Acme/widgets","private":true})
}

fn pr() -> Value {
    let mut pr = pull(7, json!({}));
    pr["base"]["repo"] = private();
    pr
}

fn branch() -> Value {
    json!({
        "name":"main","commit":{"sha":"c".repeat(40)},
        "protected":false,"protection":{"enabled":false,
        "required_status_checks":{"enforcement_level":"off","contexts":[],"checks":[]}}
    })
}

fn policy(mock: &Mock, repo: Value, branch: Value) {
    mock.reply(200, vec![], pr());
    mock.reply(403, vec![], plan());
    mock.reply(200, vec![], repo);
    mock.reply(200, vec![], branch);
}

fn job(conclusion: &str) -> Value {
    json!({"name":"Verification","head_sha":head(),"app":{"id":15368},
        "status":"completed","conclusion":conclusion})
}

fn reports(mock: &Mock, jobs: Value) {
    mock.reply(200, vec![], json!({"check_runs":jobs}));
    mock.reply(200, vec![], json!({"statuses":[],"sha":head()}));
}

#[tokio::test]
async fn other_denials_never_enable_private_checks() {
    for (cloud, message) in [
        (false, plan()),
        (true, json!({"message":"Forbidden"})),
        (true, {
            let mut msg = plan();
            msg["documentation_url"] = json!("other");
            msg
        }),
    ] {
        let (mut app, mock) = ready().await;
        app.client.dotcom = cloud;
        mock.reply(200, vec![], pr());
        mock.reply(403, vec![], message);
        assert!(matches!(
            app.checks(&repo(), 7, None).await,
            Err(GitHubApiError::Status { status: 403, .. })
        ));
        assert_eq!(requests(&mock).len(), 2);
    }
}

#[tokio::test]
async fn ambiguous_or_protected_branches_remain_blocked() {
    let (app, mock) = dotcom().await;
    for (repository, key, value) in [
        (
            json!({"full_name":"Acme/widgets","private":false}),
            "/protected",
            json!(false),
        ),
        (
            json!({"full_name":"Acme/other","private":true}),
            "/protected",
            json!(false),
        ),
        (private(), "/protected", json!(true)),
        (private(), "/name", json!("wrong-branch")),
        (private(), "/protection/enabled", Value::Null),
        (
            private(),
            "/protection/required_status_checks/contexts",
            json!(["ci"]),
        ),
        (private(), "/commit/sha", json!(moved())),
    ] {
        let mut b = branch();
        *b.pointer_mut(key).unwrap() = value;
        policy(&mock, repository, b);
        assert!(matches!(
            app.checks(&repo(), 7, None).await,
            Err(GitHubApiError::ChecksUnavailable(_))
        ));
    }
}

#[tokio::test]
async fn only_successful_actions_on_this_head_count_and_all_other_checks_still_apply() {
    let (app, mock) = dotcom().await;
    let mut other = job("success");
    other["app"]["id"] = json!(1);
    for jobs in [json!([]), json!([other])] {
        policy(&mock, private(), branch());
        reports(&mock, jobs);
        assert!(
            matches!(app.checks(&repo(),7,None).await,Err(GitHubApiError::ChecksUnavailable(s)) if s.contains("pull_request"))
        );
    }
    let mut pending = job("success");
    pending["status"] = json!("in_progress");
    for (jobs, required, state) in [
        (json!([job("neutral")]), None, ChecksState::Failed),
        (
            json!([job("failure"), job("success")]),
            None,
            ChecksState::Failed,
        ),
        (json!([pending]), None, ChecksState::Pending),
        (
            json!([job("success")]),
            Some(vec!["missing".to_owned()]),
            ChecksState::Pending,
        ),
        (json!([job("success")]), None, ChecksState::Passed),
    ] {
        policy(&mock, private(), branch());
        reports(&mock, jobs);
        assert_eq!(
            app.checks(&repo(), 7, required.as_deref())
                .await
                .unwrap()
                .state,
            state
        );
    }
    let mut stale = job("success");
    stale["head_sha"] = json!(moved());
    for rejected in [job("skipped"), stale] {
        policy(&mock, private(), branch());
        mock.reply(200, vec![], json!({"check_runs":[rejected]}));
        assert!(app.checks(&repo(), 7, None).await.is_err());
    }
}

#[tokio::test]
async fn rechecks_before_merging_the_pinned_head() {
    let (app, mock) = dotcom().await;
    let merge = || async {
        app.merge(
            &repo(),
            7,
            MergeMethod::Merge,
            &head(),
            "main",
            QueueWait::default(),
        )
        .await
    };
    policy(&mock, private(), branch());
    reports(&mock, json!([]));
    assert!(matches!(
        merge().await,
        Err(GitHubApiError::ChecksUnavailable(_))
    ));
    policy(&mock, private(), branch());
    reports(&mock, json!([job("failure")]));
    assert!(matches!(
        merge().await,
        Ok(MergeOutcome::ChecksFailed { .. })
    ));
    assert!(requests(&mock).iter().all(|(method, _)| method == "GET"));
    policy(&mock, private(), branch());
    reports(&mock, json!([job("success")]));
    no_queue(&mock);
    mock.reply(200, vec![], json!({"merged":true,"sha":moved()}));
    assert!(matches!(merge().await, Ok(MergeOutcome::Merged { .. })));
    assert_eq!(mock.seen().last().unwrap().body["sha"], head());
}

pub(in super::super) fn no_ci(mock: &Mock) {
    policy(mock, private(), branch());
    reports(mock, json!([]));
}

#[tokio::test]
async fn plan_response_does_not_override_quota_holds() {
    let (app, mock) = dotcom().await;
    mock.reply(200, vec![], pr());
    mock.reply(403, vec![("x-ratelimit-remaining", "0".into())], plan());
    assert!(matches!(
        app.checks(&repo(), 7, None).await,
        Err(GitHubApiError::Retryable { .. })
    ));
    assert_eq!(requests(&mock).len(), 2);
}
