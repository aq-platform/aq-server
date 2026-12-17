use super::*;

#[tokio::test]
async fn await_checks_completes_once_with_passed_failed_conflict_closed_or_timeout() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    let open = || pull(7, json!({}));
    let ok = || runs(&[("unit", "completed", Some("success"))]);
    let pending = || runs(&[("unit", "in_progress", None)]);

    poll(&mock, open(), open(), ok());
    let p = poll_of(&delivery, 1_000, 5_000).await;
    let c = p.completion.unwrap();
    assert_eq!((c.outcome, c.output), ("passed", json!({})));
    let seen = p.observed.unwrap();
    assert_eq!(seen.checks_state, "passed");
    // The checks were evaluated on the pull request's head.
    assert_eq!(seen.checks_head.as_deref(), Some("a".repeat(40).as_str()));

    poll(
        &mock,
        open(),
        open(),
        runs(&[("unit", "completed", Some("failure"))]),
    );
    let p = poll_of(&delivery, 1_000, 5_000).await;
    let c = p.completion.unwrap();
    assert_eq!(
        (c.outcome, c.output),
        ("failed", json!({"names": ["unit"]}))
    );
    let seen = p.observed.unwrap();
    assert_eq!(seen.checks_failed, ["unit"]);
    assert_eq!(seen.checks_head.as_deref(), Some("a".repeat(40).as_str()));

    // A conflict is found before the checks are read.
    mock.reply(
        200,
        vec![],
        pull(7, json!({"mergeable": false, "mergeable_state": "dirty"})),
    );
    let p = poll_of(&delivery, 1_000, 5_000).await;
    assert_eq!(p.completion.unwrap().outcome, "conflict");
    let seen = p.observed.unwrap();
    assert_eq!(seen.mergeable, "conflicting");
    // No checks were evaluated, so no head is claimed for them.
    assert_eq!((seen.checks_state, seen.checks_head), ("none", None));

    // Closed without a merge (and merged elsewhere) is `closed`.
    mock.reply(200, vec![], pull(7, json!({"state": "closed"})));
    assert_eq!(
        step(&delivery, 1_000, 5_000).await.unwrap().outcome,
        "closed"
    );

    // Pending before the deadline: no completion. At the deadline: timeout.
    poll(&mock, open(), open(), pending());
    let p = poll_of(&delivery, 4_999, 5_000).await;
    assert!(p.completion.is_none());
    assert_eq!(p.observed.unwrap().checks_state, "pending");
    poll(&mock, open(), open(), pending());
    let c = step(&delivery, 5_000, 5_000).await.unwrap();
    assert_eq!((c.outcome, c.output), ("timeout", json!({})));

    // A read that fails decides nothing; the deadline still ends the wait.
    mock.reply(503, vec![], json!({"message": "down"}));
    assert!(step(&delivery, 1_000, 5_000).await.is_none());
    mock.reply(503, vec![], json!({"message": "down"}));
    assert_eq!(
        step(&delivery, 9_000, 5_000).await.unwrap().outcome,
        "timeout"
    );

    // A decision that is made wins over a deadline that has also passed.
    poll(&mock, open(), open(), ok());
    assert_eq!(
        step(&delivery, 9_000, 5_000).await.unwrap().outcome,
        "passed"
    );
}

#[test]
fn the_wait_is_bounded_by_the_longest_check_wait_setting() {
    assert_eq!(bounded_wait_ms(1_800_000, 3_600_000), 1_800_000);
    assert_eq!(bounded_wait_ms(604_800_000, 3_600_000), 3_600_000);
}

#[tokio::test]
async fn a_legacy_wait_holds_explicitly_when_the_owner_moves_the_pr_head() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    mock.reply(
        200,
        vec![],
        pull(
            7,
            json!({"head":{"ref":format!("aq/{TASK}"),"sha":sha('b')}}),
        ),
    );
    let run = delivery
        .step(
            FrozenCommand::new(
                Uuid::new_v4(),
                "pull_request.await_checks",
                &json!({"pull_request":7,"result_head":sha('a'),"deadline_at_ms":5000}),
            ),
            &target(),
            1000,
        )
        .await
        .unwrap();
    let held = done(run.step.expect("a changed head must not silently wait"));
    assert_eq!(held.outcome, "conflict");
    assert_eq!(held.diagnostic, Some(crate::commands::PR_HEAD_HOLD));
    assert!(held.detail.unwrap().contains("Retry delivery"));
    assert!(run.observed.unwrap().checks_head.is_none());
    assert!(git.operations().is_empty());
}

#[tokio::test]
async fn a_check_poll_requires_a_frozen_head_and_tracked_base_for_a_behind_repair() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    let mut old_target = target();
    old_target.git.binding_generation -= 1;
    let stale = json!({
        "pull_request": 7, "result_head": sha('a'), "check_target": old_target,
        "required": ["check", "deployment"], "deadline_at_ms": 5_000
    });
    for (now, outcome) in [(1_000, None), (5_000, Some("timeout"))] {
        let run = delivery
            .step(
                FrozenCommand::new(Uuid::new_v4(), "pull_request.await_checks", &stale),
                &target(),
                now,
            )
            .await
            .unwrap();
        assert_eq!(run.step.map(|step| done(step).outcome), outcome);
    }
    assert!(mock.seen().is_empty());

    let behind = || pull(7, json!({"mergeable_state": "behind"}));
    mock.reply(200, vec![], behind());
    mock.reply(503, vec![], json!({"message":"comparison unavailable"}));
    assert!(poll_result(&delivery, 7, &sha('b')).await.is_none());
    mock.reply(200, vec![], behind());
    assert!(poll_of(&delivery, 1_000, 5_000).await.completion.is_none());

    let current = pull(7, json!({}));
    let retargeted = pull(
        7,
        json!({"mergeable_state": "behind", "base": {"ref": "other", "sha": sha('d')}}),
    );
    poll(&mock, current.clone(), retargeted, runs(&[]));
    assert!(poll_result(&delivery, 7, &sha('a')).await.is_none());

    // A different head merged between the two reads. This wait is over.
    let merged = pull(
        7,
        json!({"state":"closed","merged":true,"head":{"ref":format!("aq/{TASK}"),"sha":sha('b')}}),
    );
    poll(&mock, current.clone(), merged, runs(&[]));
    let closed = poll_result(&delivery, 7, &sha('a')).await.unwrap();
    assert_eq!((closed.outcome, closed.diagnostic), ("closed", None));

    let advanced = pull(7, json!({"base": {"ref": "main", "sha": sha('d')}}));
    poll(
        &mock,
        current.clone(),
        advanced,
        runs(&[
            ("check", "completed", Some("success")),
            ("deployment", "completed", Some("success")),
        ]),
    );
    assert!(poll_result(&delivery, 7, &sha('a')).await.is_none());

    // Behind its base, the checks decide: pending waits, a failure is
    // `failed`, and green without a recorded refresh is the update conflict.
    poll(&mock, current.clone(), behind(), runs(&[]));
    assert!(poll_result(&delivery, 7, &sha('a')).await.is_none());
    let checks = |check| runs(&[check, ("deployment", "completed", Some("success"))]);
    poll(
        &mock,
        current.clone(),
        behind(),
        checks(("check", "completed", Some("failure"))),
    );
    let failed = poll_result(&delivery, 7, &sha('a')).await.unwrap();
    assert_eq!((failed.outcome, failed.diagnostic), ("failed", None));
    poll(
        &mock,
        current,
        behind(),
        checks(("check", "completed", Some("success"))),
    );
    let behind = poll_result(&delivery, 7, &sha('a')).await.unwrap();
    assert_eq!(
        (behind.outcome, behind.diagnostic),
        ("conflict", Some("behind_base"))
    );
    assert!(git.operations().is_empty());
}

/// The live shape of #347 (2026-11-28): the wait's first read of the pull
/// request is answered, the check read after it hits the GitHub App's hourly
/// rate limit. The look records the pull request with no checks evaluated
/// (`none`) and decides nothing; once the limit lifts, the same look sees
/// every required check green on the head and passes.
#[tokio::test]
async fn a_rate_limited_check_read_decides_nothing_and_the_next_look_passes() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    mock.reply(200, vec![], pull(7, json!({})));
    let limited = vec![
        ("x-ratelimit-remaining", "0".into()),
        ("x-ratelimit-reset", "1795910400".into()),
    ];
    mock.reply(403, limited, json!({"message": "API rate limit exceeded"}));
    let p = poll_of(&delivery, 1_000, 5_000).await;
    assert!(p.completion.is_none());
    let seen = p.observed.unwrap();
    assert_eq!((seen.checks_state, seen.checks_head), ("none", None));

    poll(
        &mock,
        pull(7, json!({})),
        pull(7, json!({})),
        runs(&[("unit", "completed", Some("success"))]),
    );
    let p = poll_of(&delivery, 2_000, 5_000).await;
    assert_eq!(p.completion.unwrap().outcome, "passed");
    assert_eq!(p.observed.unwrap().checks_head, Some(sha('a')));
}

/// A required check GitHub has not reported on the head keeps the wait open
/// however many other checks passed, and the deadline ends it as `timeout`.
#[tokio::test]
async fn a_missing_required_check_waits_until_the_deadline() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    let others = || {
        runs(&[
            ("lint", "completed", Some("success")),
            ("docs", "completed", Some("success")),
        ])
    };
    poll(&mock, pull(7, json!({})), pull(7, json!({})), others());
    let p = poll_of(&delivery, 1_000, 5_000).await;
    assert!(p.completion.is_none());
    assert_eq!(p.observed.unwrap().checks_state, "pending");
    poll(&mock, pull(7, json!({})), pull(7, json!({})), others());
    let c = step(&delivery, 5_000, 5_000).await.unwrap();
    assert_eq!(c.outcome, "timeout");
}

#[tokio::test]
async fn private_pull_without_ci_gets_a_visible_reason_and_a_finite_wait() {
    let git = FakeGit::start(healthy);
    let (mut app, mock) = app().await;
    app.client.dotcom = true;
    mock.token("ghs_cmd", Utc::now() + Span::hours(1));
    let delivery = Delivery::new(git.git(), Arc::new(app));
    for now in [4_999, 5_000] {
        mock.reply(200, vec![], pull(7, json!({})));
        super::super::pulls::private::no_ci(&mock);
        let poll = poll_of(&delivery, now, 5_000).await;
        let seen = poll.observed.unwrap();
        assert!(
            seen.checks_log
                .unwrap()
                .tail
                .contains("pull_request workflow")
        );
        if now < 5_000 {
            assert_eq!(seen.checks_state, "pending");
            assert!(poll.completion.is_none());
        } else {
            assert_eq!(seen.checks_state, "failed");
            let c = poll.completion.unwrap();
            assert_eq!(c.outcome, "failed");
            assert_eq!(c.diagnostic, Some("github_checks_unavailable"));
            assert!(
                c.output["names"][0]
                    .as_str()
                    .unwrap()
                    .contains("Enable Actions")
            );
        }
    }
}
