//! Release receipts from representative `GET /actions/runs` records.
use super::*;
use crate::github::release_checks::{ReleaseState, ReleaseTarget, Verdict, WorkflowRun, evaluate};

fn sha() -> String {
    "a".repeat(40)
}
fn other() -> String {
    "b".repeat(40)
}
fn target() -> ReleaseTarget {
    ReleaseTarget {
        owner: "Acme".into(),
        name: "widgets".into(),
        branch: "main".into(),
        workflows: vec!["ci.yml".into(), "server-image.yml".into()],
    }
}
/// A push run on `main` of `Acme/widgets`, as GitHub lists it.
fn run(id: u64, file: &str, status: &str, conclusion: Option<&str>) -> Value {
    json!({
        "id": id, "run_attempt": 1, "name": file.trim_end_matches(".yml"),
        "path": format!(".github/workflows/{file}"), "event": "push",
        "head_branch": "main", "head_sha": sha(), "status": status, "conclusion": conclusion,
        "html_url": format!("https://github.com/Acme/widgets/actions/runs/{id}"),
        "repository": {"full_name": "Acme/widgets"}, "head_repository": {"full_name": "Acme/widgets"},
        "pull_requests": [], "created_at": "2026-12-06T10:00:00Z"
    })
}
fn runs(values: &[Value]) -> Vec<WorkflowRun> {
    values
        .iter()
        .map(|v| serde_json::from_value(v.clone()).unwrap())
        .collect()
}
fn with(mut v: Value, key: &str, value: Value) -> Value {
    v[key] = value;
    v
}

#[test]
fn both_successful_push_runs_on_the_exact_commit_qualify() {
    let listed = runs(&[
        run(11, "ci.yml", "completed", Some("success")),
        run(12, "server-image.yml", "completed", Some("success")),
    ]);
    let read = evaluate(&target(), &sha(), Some(&sha()), &listed);
    assert_eq!(read.state, ReleaseState::Qualified);
    assert_eq!(read.repository, "Acme/widgets");
    assert_eq!((read.event, read.branch.as_str()), ("push", "main"));
    assert_eq!(read.commit, sha());
    let ids: Vec<_> = read
        .checks
        .iter()
        .map(|c| (c.workflow.as_str(), c.verdict, c.run.as_ref().unwrap().id))
        .collect();
    assert_eq!(
        ids,
        [
            ("ci.yml", Verdict::Passed, 11),
            ("server-image.yml", Verdict::Passed, 12)
        ]
    );
    let shown = serde_json::to_value(&read).unwrap();
    assert_eq!(shown["state"], "qualified");
    assert_eq!(shown["checks"][0]["run"]["conclusion"], "success");
    assert_eq!(shown["checks"][1]["run"]["id"], 12);
    assert!(shown["ignored_runs"].as_array().unwrap().is_empty());
}

#[test]
fn an_outstanding_or_missing_check_stays_pending() {
    for second in [
        vec![run(12, "server-image.yml", "in_progress", None)],
        vec![run(12, "server-image.yml", "queued", None)],
        vec![],
    ] {
        let mut values = vec![run(11, "ci.yml", "completed", Some("success"))];
        values.extend(second.clone());
        let read = evaluate(&target(), &sha(), Some(&sha()), &runs(&values));
        assert_eq!(read.state, ReleaseState::Pending, "{second:?}");
        let expected = if second.is_empty() {
            Verdict::Missing
        } else {
            Verdict::Pending
        };
        assert_eq!(read.checks[1].verdict, expected);
    }
    // One check already failed while the other runs: still pending until both finish,
    // with the failure visible on its check.
    let read = evaluate(
        &target(),
        &sha(),
        Some(&sha()),
        &runs(&[
            run(11, "ci.yml", "completed", Some("failure")),
            run(12, "server-image.yml", "in_progress", None),
        ]),
    );
    assert_eq!(read.state, ReleaseState::Pending);
    assert_eq!(read.checks[0].verdict, Verdict::Failed);
}

#[test]
fn a_cancelled_run_does_not_qualify_and_is_not_a_test_failure() {
    let listed = runs(&[
        run(11, "ci.yml", "completed", Some("success")),
        run(12, "server-image.yml", "completed", Some("cancelled")),
    ]);
    // The commit is still main's head: cancelled.
    let read = evaluate(&target(), &sha(), Some(&sha()), &listed);
    assert_eq!(read.state, ReleaseState::Cancelled);
    assert_eq!(read.checks[1].verdict, Verdict::Cancelled);
    // main moved on (server-image cancels the older push run): superseded.
    let read = evaluate(&target(), &sha(), Some(&other()), &listed);
    assert_eq!(read.state, ReleaseState::Superseded);
    assert_eq!(read.checks[1].verdict, Verdict::Superseded);
    // A stale run is superseded too.
    let stale = runs(&[
        run(11, "ci.yml", "completed", Some("success")),
        run(12, "server-image.yml", "completed", Some("stale")),
    ]);
    assert_eq!(
        evaluate(&target(), &sha(), Some(&sha()), &stale).state,
        ReleaseState::Superseded
    );
    // A real failure outranks a cancellation.
    let both = runs(&[
        run(11, "ci.yml", "completed", Some("failure")),
        run(12, "server-image.yml", "completed", Some("cancelled")),
    ]);
    assert_eq!(
        evaluate(&target(), &sha(), Some(&sha()), &both).state,
        ReleaseState::Failed
    );
    for conclusion in [
        "failure",
        "timed_out",
        "startup_failure",
        "neutral",
        "skipped",
    ] {
        let listed = runs(&[
            run(11, "ci.yml", "completed", Some(conclusion)),
            run(12, "server-image.yml", "completed", Some("success")),
        ]);
        let read = evaluate(&target(), &sha(), Some(&sha()), &listed);
        assert_eq!(read.state, ReleaseState::Failed, "{conclusion}");
    }
}

#[test]
fn a_green_run_for_a_pull_request_another_commit_branch_or_repository_cannot_qualify() {
    let image = run(12, "server-image.yml", "completed", Some("success"));
    let green_ci = run(11, "ci.yml", "completed", Some("success"));
    for (impostor, reason) in [
        (
            with(green_ci.clone(), "event", json!("pull_request")),
            "not_a_push",
        ),
        (
            with(green_ci.clone(), "event", json!("merge_group")),
            "not_a_push",
        ),
        (
            with(green_ci.clone(), "event", json!("workflow_dispatch")),
            "not_a_push",
        ),
        (
            with(green_ci.clone(), "head_sha", json!(other())),
            "other_commit",
        ),
        (
            with(green_ci.clone(), "head_branch", json!("aq/task-1")),
            "other_branch",
        ),
        (
            with(
                green_ci.clone(),
                "repository",
                json!({"full_name": "Fork/widgets"}),
            ),
            "other_repository",
        ),
        (
            with(
                green_ci.clone(),
                "head_repository",
                json!({"full_name": "Fork/widgets"}),
            ),
            "other_repository",
        ),
        (
            with(
                green_ci.clone(),
                "path",
                json!(".github/workflows/release.yml"),
            ),
            "not_required",
        ),
    ] {
        let read = evaluate(
            &target(),
            &sha(),
            Some(&sha()),
            &runs(&[impostor.clone(), image.clone()]),
        );
        assert_eq!(read.state, ReleaseState::Pending, "{impostor}");
        assert_eq!(read.checks[0].verdict, Verdict::Missing);
        assert_eq!(read.ignored_runs.len(), 1);
        assert_eq!(read.ignored_runs[0].reason, reason);
    }
    // A failed push run is not rescued by a green pull-request run on the same commit.
    let read = evaluate(
        &target(),
        &sha(),
        Some(&sha()),
        &runs(&[
            run(10, "ci.yml", "completed", Some("failure")),
            with(
                run(13, "ci.yml", "completed", Some("success")),
                "event",
                json!("pull_request"),
            ),
            image,
        ]),
    );
    assert_eq!(read.state, ReleaseState::Failed);
    assert_eq!(read.checks[0].run.as_ref().unwrap().id, 10);
}

#[test]
fn the_newest_push_run_of_a_workflow_decides() {
    // An older cancelled run, then a newer successful one (a second push of the commit).
    let listed = runs(&[
        run(10, "ci.yml", "completed", Some("cancelled")),
        run(14, "ci.yml", "completed", Some("success")),
        run(12, "server-image.yml", "completed", Some("success")),
    ]);
    let read = evaluate(&target(), &sha(), Some(&sha()), &listed);
    assert_eq!(read.state, ReleaseState::Qualified);
    assert_eq!(read.checks[0].run.as_ref().unwrap().id, 14);
    // A re-run in progress makes the check pending again.
    let rerun = with(
        run(12, "server-image.yml", "queued", None),
        "run_attempt",
        json!(2),
    );
    let listed = runs(&[run(14, "ci.yml", "completed", Some("success")), rerun]);
    assert_eq!(
        evaluate(&target(), &sha(), Some(&sha()), &listed).state,
        ReleaseState::Pending
    );
}

#[tokio::test]
async fn the_read_lists_runs_by_commit_and_reads_the_branch_with_get_only() {
    let (app, mock) = app().await;
    let expires = Utc::now() + Span::hours(1);
    mock.token("installation-secret", expires);
    mock.reply(
        200,
        vec![],
        json!({"total_count": 3, "workflow_runs": [
            run(11, "ci.yml", "completed", Some("success")),
            with(run(13, "ci.yml", "completed", Some("success")), "event", json!("pull_request")),
            run(12, "server-image.yml", "completed", Some("success")),
        ]}),
    );
    mock.reply(
        200,
        vec![],
        json!({"name": "main", "commit": {"sha": sha()}}),
    );
    let read = app.release_checks(&target(), &sha()).await.unwrap();
    assert_eq!(read.state, ReleaseState::Qualified);
    assert_eq!(read.branch_head.as_deref(), Some(sha().as_str()));
    assert_eq!(read.ignored_runs.len(), 1);
    let seen = mock.seen();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].path, "/api/v3/app/installations/77/access_tokens");
    assert_eq!(seen[0].body, json!({"repositories": ["widgets"]}));
    assert_eq!(seen[1].method, "GET");
    assert_eq!(seen[1].path, "/api/v3/repos/Acme/widgets/actions/runs");
    let query = seen[1].query.clone().unwrap();
    assert!(query.contains(&format!("head_sha={}", sha())), "{query}");
    assert_eq!(
        seen[1].headers["authorization"],
        "Bearer installation-secret"
    );
    assert_eq!(seen[2].method, "GET");
    assert_eq!(seen[2].path, "/api/v3/repos/Acme/widgets/branches/main");
    // The token never reaches the result.
    assert!(
        !serde_json::to_string(&read)
            .unwrap()
            .contains("installation-secret")
    );
}

#[tokio::test]
async fn invalid_input_is_refused_before_any_request() {
    let (app, mock) = app().await;
    for commit in ["A".repeat(40), "a".repeat(39), "main".into()] {
        let error = app.release_checks(&target(), &commit).await.unwrap_err();
        assert_eq!(error.code(), "github_invalid_input");
    }
    let mut bad = target();
    bad.branch = "../x".into();
    assert!(app.release_checks(&bad, &sha()).await.is_err());
    assert!(mock.seen().is_empty());
}

#[test]
fn the_production_feature_string_is_the_single_cargo_features_entry() {
    use crate::github::release_checks::workflow_features;
    let workflow = "env:\n  SERVER_REPO: x\n  CARGO_FEATURES: a,b # flags\n  CARGO_PROFILE: ci-image\n\
                    jobs:\n  image:\n    steps:\n      - with:\n          build-args: |\n\
                    \x20           CARGO_FEATURES=${{ env.CARGO_FEATURES }}\n";
    assert_eq!(workflow_features(workflow).as_deref(), Some("a,b"));
    assert_eq!(
        workflow_features("env:\n  CARGO_FEATURES: \"a,c\"\n").as_deref(),
        Some("a,c")
    );
    assert_eq!(workflow_features("env:\n  CARGO_PROFILE: ci-image\n"), None);
    assert_eq!(
        workflow_features("  CARGO_FEATURES: a\n  CARGO_FEATURES: b\n"),
        None
    );
    // The checked-in workflow names the string scripts/release-pair.py pins.
    let checked_in = include_str!("../../../../../.github/workflows/server-image.yml");
    let pinned = include_str!("../../../../../scripts/release-pair.py");
    let features = workflow_features(checked_in).expect("server-image.yml CARGO_FEATURES");
    assert!(pinned.contains(&format!("PRODUCTION_FEATURES = \"{features}\"")));
}

#[tokio::test]
async fn production_features_read_the_workflow_at_each_commit_with_get_only() {
    use base64::Engine;
    let (app, mock) = app().await;
    mock.token("installation-secret", Utc::now() + Span::hours(1));
    let encoded = |text: &str| {
        let b64 = base64::engine::general_purpose::STANDARD.encode(text);
        // GitHub wraps the base64 body at 60 columns.
        let wrapped: Vec<String> = b64
            .as_bytes()
            .chunks(60)
            .map(|c| String::from_utf8(c.to_vec()).unwrap())
            .collect();
        json!({"type": "file", "encoding": "base64", "content": wrapped.join("\n")})
    };
    mock.reply(200, vec![], encoded("env:\n  CARGO_FEATURES: a,b\n"));
    mock.reply(404, vec![], json!({"message": "Not Found"}));
    let read = app
        .production_features(&target(), &[&sha(), &other()])
        .await
        .unwrap();
    assert_eq!(read, [Some("a,b".to_owned()), None]);
    let error = app
        .production_features(&target(), &["main"])
        .await
        .unwrap_err();
    assert_eq!(error.code(), "github_invalid_input");
    let seen = mock.seen();
    assert_eq!(seen.len(), 3);
    for (call, commit) in seen[1..].iter().zip([sha(), other()]) {
        assert_eq!(call.method, "GET");
        assert_eq!(
            call.path,
            "/api/v3/repos/Acme/widgets/contents/.github/workflows/server-image.yml"
        );
        assert_eq!(
            call.query.as_deref(),
            Some(format!("ref={commit}").as_str())
        );
    }
}
