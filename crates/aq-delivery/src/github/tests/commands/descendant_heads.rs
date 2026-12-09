use super::*;

fn commit(head: &str, parents: &[&str]) -> Value {
    json!({"sha": head, "parents": parents.iter().map(|parent| json!({"sha":parent})).collect::<Vec<_>>(),
        "commit": {}})
}

fn compare(mock: &Mock, ancestor: &str, (ahead, behind): (usize, usize), commits: &[Value]) {
    mock.reply(
        200,
        vec![],
        json!({"merge_base_commit":{"sha":ancestor},
        "ahead_by":ahead,"behind_by":behind,"commits":commits}),
    );
}

fn protect(mock: &Mock) {
    mock.reply(
        200,
        vec![],
        json!([{"type":"required_status_checks","parameters":{
            "required_status_checks":[{"context":"CI"}]
        }}]),
    );
    mock.reply(200, vec![], json!({"name":"main","protected":true}));
}

fn updated(head: &str) -> Value {
    pull(7, json!({"head":{"ref":format!("aq/{TASK}"),"sha":head}}))
}

fn report(mock: &Mock, pr: Value, conclusion: Option<&str>) {
    mock.reply(200, vec![], pr);
    protect(mock);
    mock.reply(200, vec![], runs(&[("CI", "completed", conclusion)]));
    mock.reply(200, vec![], no_statuses());
}

async fn wait(delivery: &Delivery, owner: Option<u64>) -> crate::commands::Run {
    delivery
        .step(
            FrozenCommand::new(
                Uuid::new_v4(),
                "pull_request.await_checks",
                &json!({
                    "pull_request":7,"result_head":sha('a'),"check_target":target(),
                    "deadline_at_ms":5000,"pr_head_owner_id":owner
                }),
            ),
            &target(),
            1000,
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn pr185_update_branch_merges_use_green_checks_on_the_advanced_head() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    let (result, main, first, head, fork) = (sha('a'), sha('c'), sha('d'), sha('e'), sha('f'));
    let base_commits: Vec<_> = (1..=47).map(|n| format!("{n:040x}")).collect();
    let mut extras = Vec::new();
    let mut parent = fork.as_str();
    for id in &base_commits {
        extras.push(commit(id, &[parent]));
        parent = id;
    }
    extras.push(commit(&first, &[&result, parent]));
    extras.push(commit(&main, &[parent]));
    let mut merge = commit(&head, &[&first, &main]);
    merge["author"] = json!({"id": 42, "login": "agent-queue-train[bot]"});
    extras.push(merge.clone());
    let pr_only = [commit(&result, &[&fork]), extras[47].clone(), merge];
    for conclusion in [None, Some("success")] {
        mock.reply(200, vec![], updated(&head));
        compare(&mock, &result, (50, 0), &extras);
        protect(&mock);
        compare(&mock, &main, (3, 0), &pr_only);
        report(&mock, updated(&head), conclusion);
        let run = wait(&delivery, None).await;
        let seen = run.observed.unwrap();
        assert_eq!(seen.checks_head.as_deref(), Some(head.as_str()));
        if conclusion.is_none() {
            assert!(run.step.is_none());
        } else {
            let passed = done(run.step.unwrap());
            assert_eq!(passed.outcome, "passed");
            let proof = passed.head_evidence.unwrap();
            assert_eq!(
                (&proof.published_head, &proof.head, &proof.base_head),
                (&result, &head, &main)
            );
            assert_eq!(
                (proof.ahead_by, proof.base_merges, proof.owner_commits),
                (50, 2, 0)
            );
        }
    }
    assert!(git.operations().is_empty());
    assert!(paths(&mock).iter().all(|(method, _)| method == "GET"));
    assert!(
        paths(&mock)
            .iter()
            .any(|(_, path)| path == &format!("/commits/{head}/check-runs"))
    );
}

#[tokio::test]
async fn rewritten_heads_and_unapproved_extra_commits_are_held() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    let (result, head, fork) = (sha('a'), sha('e'), sha('f'));
    let extra = commit(&head, &[&fork]);
    mock.reply(200, vec![], updated(&head));
    compare(&mock, &fork, (1, 1), &[extra]);
    let run = wait(&delivery, None).await;
    let held = done(run.step.unwrap());
    assert_eq!(held.outcome, "conflict");
    assert_eq!(held.diagnostic, Some(crate::commands::PR_HEAD_HOLD));
    assert!(held.detail.unwrap().contains("does not descend"));
    assert!(run.observed.unwrap().checks_head.is_none());

    let side = sha('d');
    let merge = commit(&head, &[&result, &side]);
    let extra = [commit(&side, &[&fork]), merge];
    mock.reply(200, vec![], updated(&head));
    compare(&mock, &result, (2, 0), &extra);
    protect(&mock);
    compare(
        &mock,
        &fork,
        (3, 1),
        &[
            commit(&result, &[&fork]),
            extra[0].clone(),
            extra[1].clone(),
        ],
    );
    let run = wait(&delivery, None).await;
    let completion = done(run.step.unwrap());
    assert_eq!(completion.outcome, "conflict");
    assert!(
        completion
            .detail
            .unwrap()
            .contains("outside the protected base")
    );
    assert!(run.observed.unwrap().checks_head.is_none());

    let mut extra = commit(&head, &[&result]);
    extra["author"] = json!({"id":7});
    extra["committer"] = json!({"id":7});
    extra["commit"]["verification"] = json!({"verified":true,"reason":"valid"});
    for owner in [None, Some(8), Some(7)] {
        mock.reply(200, vec![], updated(&head));
        compare(&mock, &result, (1, 0), std::slice::from_ref(&extra));
        protect(&mock);
        compare(
            &mock,
            &fork,
            (2, 1),
            &[commit(&result, &[&fork]), extra.clone()],
        );
        if owner == Some(7) {
            report(&mock, updated(&head), Some("success"));
        }
        let run = wait(&delivery, owner).await;
        let completion = done(run.step.unwrap());
        if owner == Some(7) {
            assert_eq!(completion.outcome, "passed");
            assert_eq!(completion.head_evidence.unwrap().owner_commits, 1);
        } else {
            assert_eq!(completion.outcome, "conflict");
            assert!(completion.detail.unwrap().contains("non-merge"));
            assert!(run.observed.unwrap().checks_head.is_none());
        }
    }
    assert!(git.operations().is_empty());
}

#[tokio::test]
async fn branch_publication_reconciles_a_remote_descendant_without_pushing() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    let (result, head) = (sha('a'), sha('e'));
    mock.reply(
        200,
        vec![],
        json!([{"ref":task_branch(TASK),"object":{"type":"commit","sha":head}}]),
    );
    compare(&mock, &result, (2, 0), &[commit(&sha('c'), &[&result])]);
    let request = json!({"task":TASK,"result_head":result,"expected_old":sha('1')});
    let run = delivery
        .step(
            FrozenCommand::new(Uuid::new_v4(), "branch.publish", &request),
            &target(),
            0,
        )
        .await
        .unwrap();
    let completion = done(run.step.unwrap());
    assert_eq!(
        (completion.outcome, completion.output),
        ("published", json!({"head":result}))
    );
    let proof: Value = serde_json::from_str(&completion.detail.unwrap()).unwrap();
    assert_eq!(proof["observed_head"], head);
    assert_eq!(proof["caused_by_this_operation"], false);
    assert!(git.operations().is_empty());
}
