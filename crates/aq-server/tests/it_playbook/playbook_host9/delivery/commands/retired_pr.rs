use super::*;

#[tokio::test]
async fn newer_result_opens_a_new_pr_when_previous_merge_is_cached_as_open() {
    newer_result_after_merge('a').await;
}

#[tokio::test]
async fn already_published_newer_result_opens_a_new_pr_and_ignores_the_old_wait() {
    newer_result_after_merge('e').await;
}

async fn newer_result_after_merge(forge_head: char) {
    let (h, fake) = harness().await;
    let (task, old) = h.stopped(h.scope.project_id, "success");
    let input = json!({"task": task});
    h.accepted("branch.publish", input.clone()).await;
    assert_eq!(h.pass().await, 1);
    h.accepted("pull_request.open", input.clone()).await;
    assert_eq!(h.pass().await, 1);
    h.acknowledge_ready(None, true).await;

    // GitHub merged the first PR outside delivery, as with #489 and #596.
    // Its immutable PR head and the reusable forge ref are separate reads.
    *fake.previous_pr.lock().unwrap() = Some(pull(PullRequestState::Merged));
    *fake.branch_head.lock().unwrap() = oid(forge_head);
    *fake.pr_head.lock().unwrap() = oid('e');
    *fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
    fake.log.lock().unwrap().clear();
    assert_eq!(
        h.read(task).await.output["facts"]["pull_request"]["state"],
        "open"
    );
    let pool = h.pool().await;
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(old.attempt_id)
        .execute(&pool)
        .await
        .unwrap();
    h.record_owner_retry(&mut pool.acquire().await.unwrap(), &old)
        .await;

    let newer = Pending {
        attempt_id: Uuid::new_v4(),
        result_id: Uuid::new_v4(),
        ..old
    };
    {
        let mut latest = h.port.latest.lock().unwrap();
        let latest = latest.get_mut(&task).unwrap();
        latest.attempt_id = newer.attempt_id;
        latest.result_id = newer.result_id;
        latest.head = oid('e');
    }
    *h.port.pending.lock().unwrap() = vec![newer];
    h.port.known.lock().unwrap().insert((task, newer.result_id));

    let published = h.accepted("branch.publish", input.clone()).await;
    assert_eq!(h.pass().await, 1);
    assert_eq!(
        h.completions().await[2],
        (
            published,
            json!({"outcome":"published","output":{"head":oid('e')}})
        )
    );
    let pushes: Vec<_> = fake
        .log
        .lock()
        .unwrap()
        .iter()
        .filter(|line| line.starts_with("publish "))
        .cloned()
        .collect();
    if forge_head == 'e' {
        assert!(
            pushes.is_empty(),
            "a forge receipt suffices after an earlier push"
        );
    } else {
        assert_eq!(
            pushes,
            [format!("publish refs/heads/aq/{task} lease {}", oid('a'))]
        );
    }
    *fake.branch_head.lock().unwrap() = oid('e');

    // A previously accepted wait can still name #7 when #8 replaces it.
    let checks = json!({"task": task, "deadline_ms": 600_000});
    let old_wait = h
        .accepted("pull_request.await_checks", checks.clone())
        .await;
    let wait_id = Uuid::parse_str(&old_wait).unwrap();
    sqlx::query("UPDATE playbook_host_operations SET observed_at_ms=$2 WHERE operation_id=$1")
        .bind(wait_id)
        .bind(h.clock())
        .execute(&pool)
        .await
        .unwrap();

    let opened = h.accepted("pull_request.open", input).await;
    let request: Value =
        sqlx::query_scalar("SELECT request FROM playbook_host_operations WHERE operation_id=$1")
            .bind(Uuid::parse_str(&opened).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(request["pull_request"].is_null());
    assert_eq!(request["retired_pull_requests"], json!([7]));
    assert_eq!(h.pass().await, 1);
    assert_eq!(
        h.completions().await[3],
        (
            opened,
            json!({"outcome":"opened","output":{"number":8,"url":"https://example.test/pr/8"}})
        )
    );

    let comparisons_before_wait = *fake.comparisons.lock().unwrap();
    h.later(DeliveryLimits::default().github_poll_interval_ms as i64);
    assert_eq!(h.pass().await, 1);
    assert_eq!(
        h.completions().await[4],
        (old_wait, json!({"outcome":"closed","output":{}}))
    );
    assert_eq!(*fake.comparisons.lock().unwrap(), comparisons_before_wait);
    assert_eq!(*fake.check_reads.lock().unwrap(), 0);
    assert_eq!(
        h.read(task).await.output["facts"]["pull_request"]["number"],
        8
    );

    let new_wait = h.accepted("pull_request.await_checks", checks).await;
    assert_eq!(h.pass().await, 1);
    assert_eq!(
        h.completions().await[5],
        (new_wait, json!({"outcome":"passed","output":{}}))
    );
    assert_eq!(*fake.check_reads.lock().unwrap(), 1);
    let held: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$1 AND decision='held')",
    )
    .bind(newer.result_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!held);
}

/// An expired hold sent work back without an owner action. Even if the legacy
/// request has a lease on the owner's commit, its next result leaves it alone.
#[tokio::test]
async fn a_result_after_an_expired_hold_preserves_the_pull_request_head() {
    let (h, fake) = harness().await;
    let (task, old) = h.stopped(h.scope.project_id, "success");
    let input = json!({"task": task});
    h.accepted("branch.publish", input.clone()).await;
    assert_eq!(h.pass().await, 1);
    h.accepted("pull_request.open", input.clone()).await;
    assert_eq!(h.pass().await, 1);
    h.acknowledge_ready(None, true).await;

    *fake.branch_head.lock().unwrap() = oid('c');
    *fake.pr_head.lock().unwrap() = oid('c');
    fake.log.lock().unwrap().clear();
    let pool = h.pool().await;
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,update_from_main,decided_at_ms)
         VALUES($1,$2,'returned','hold_expired',true,$3)",
    )
    .bind(old.result_id)
    .bind(task)
    .bind(h.clock())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(old.attempt_id)
        .execute(&pool)
        .await
        .unwrap();
    let newer = Pending {
        attempt_id: Uuid::new_v4(),
        result_id: Uuid::new_v4(),
        ..old
    };
    {
        let mut latest = h.port.latest.lock().unwrap();
        let latest = latest.get_mut(&task).unwrap();
        latest.attempt_id = newer.attempt_id;
        latest.result_id = newer.result_id;
        latest.head = oid('e');
    }
    *h.port.pending.lock().unwrap() = vec![newer];
    h.port.known.lock().unwrap().insert((task, newer.result_id));

    h.accepted("branch.publish", input).await;
    assert_eq!(h.pass().await, 1);
    let pushes: Vec<_> = (fake.log.lock().unwrap().iter())
        .filter(|line| line.starts_with("publish "))
        .cloned()
        .collect();
    assert!(pushes.is_empty());
    let hold: String = sqlx::query_scalar(
        "SELECT reason FROM delivery_decisions WHERE result_id=$1 AND decision='held'",
    )
    .bind(newer.result_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(hold, aq_delivery::result_guard::ACTORLESS_LINEAGE);
}
