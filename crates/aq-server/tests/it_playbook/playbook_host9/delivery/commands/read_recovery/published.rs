//! Task 2c3d4e5f: a result whose branch was published but whose pull request
//! was never opened. In production (canary ba8ac577, result 1ae25abf; results
//! d2d9072f, f11fd231, 25f9232d and 04106ad9) the publication operation
//! completed `published` after the run that asked for it had stopped waiting
//! for it, so no run went on to `pull_request.open`, and the task stayed held
//! as `result_ready` with the wake `delivery_reconciliation`. The next run of
//! the same result asked for the publication again and was refused
//! `reconciliation_required`: the duplicate publication looked only at the
//! aq-git journal and an observation receipt, never at the host's own retained
//! `published` answer for the exact result.
//!
//! Real here, as in the parent module: the driver's quanta, the engine on
//! protected PostgreSQL, the host's delivery commands, the operation runner,
//! the retained-publication fence and the delivery store's reads. Synthetic:
//! Graph, the result port, central Git and the forge ([`super::Fake`], whose
//! publisher journal cannot be read, as when `source_retention.git_socket`
//! reaches another aq-git installation), and the stall of the operation runner
//! ([`super::Fake::stalled`]).
use super::*;
use aq_server::playbooks::domain::delivery_store;

/// Reads the task, publishes its branch, opens its pull request, waits for its
/// checks, merges it and completes the task.
const OPENS: &str = include_str!("../../../../fixtures/delivery_opens_the_pull_request.draft.json");

/// The publication join's deadline in [`OPENS`].
const PUBLISH_JOIN_MS: i64 = 300_000;

impl Recovery {
    /// The pull requests the forge was asked to open.
    fn opened(&self) -> usize {
        let log = self.fake.log.lock().unwrap();
        log.iter().filter(|l| l.starts_with("open ")).count()
    }
    /// The completions the server's settlement was asked for.
    fn settled(&self) -> Vec<(String, Uuid)> {
        self.h.settle.calls.lock().unwrap().clone()
    }
    /// Delivery's operations of one command for the original result.
    async fn operations(&self, command: &str) -> Vec<(Uuid, String)> {
        let sql = "SELECT operation_id,status FROM playbook_host_operations WHERE namespace_id=$1 AND command_name=$2 AND request#>>'{result_ready,result_id}'=$3 ORDER BY created_at_ms,operation_id";
        let query = sqlx::query_as(sql).bind(self.h.service.namespace.namespace_id);
        let query = query
            .bind(command)
            .bind(self.original.result_id.to_string());
        query.fetch_all(&self.h.pool().await).await.unwrap()
    }
    /// What the task read adds to `result_ready` while checks run.
    async fn checking(&self) -> Option<String> {
        let mut db = self.h.pool().await.acquire().await.unwrap();
        delivery_store::checking_pr(&mut db, self.original.result_id)
            .await
            .unwrap()
    }
    /// The task read's evidence while the branch is published and no pull request is open.
    async fn published_without_pull_request(&self) -> Option<String> {
        let mut db = self.h.pool().await.acquire().await.unwrap();
        delivery_store::published_without_pull_request(&mut db, self.original.result_id)
            .await
            .unwrap()
    }
    /// The delivery wait the task read shows supervisors for the holding attempt.
    async fn task_read(&self) -> Value {
        let namespace = &self.h.service.namespace;
        let state = json!({"status": "finished", "stop": {"kind": "stopped"}});
        let hold = aq_human_work::Hold::from_authority(self.original.attempt_id, &state);
        let at = self.h.clock();
        let ns = Some((namespace.namespace_id, namespace.generation));
        let pool = self.h.pool().await;
        let wait = aq_human_work::delivery::waiting(&pool, ns, &hold, at).await;
        wait.unwrap()
    }
}

/// A delivery namespace whose active playbook is [`OPENS`], with one stopped
/// result (head `a…`) that its attempt still holds.
async fn opening() -> Recovery {
    let (h, fake) = harness().await;
    let (task, original) = h.stopped(h.scope.project_id, "success");
    h.seed_publication_result(&identity(task, &original, &oid('a')))
        .await;
    super::dispatch::eligible(&h, &original).await;
    let driver = open_driver(&h).await;
    let draft = serde_json::from_str(OPENS).unwrap();
    install_draft(&h, &driver, builtin::delivery(false), draft).await;
    Recovery {
        h,
        fake,
        driver,
        task,
        original,
    }
}

#[tokio::test]
async fn an_ordinary_delivery_reads_publishes_and_settles_after_restart() {
    let mut r = opening().await;
    for _ in 0..40 {
        r.driver.quantum().await.unwrap();
        if r.checking().await.is_some() {
            break;
        }
    }
    assert!(r.checking().await.is_some());
    let publications = r.publications().await;
    assert_eq!(publications.len(), 1);
    let publication = &publications[0];
    assert_eq!(publication.status, "published");
    assert_eq!(
        r.dispatched(r.original.result_id).await,
        [publication.operation]
    );
    let run = &publication.run;
    let effects = r.effects(run).await;
    let read = effects
        .iter()
        .find(|effect| effect.command == "work.read")
        .unwrap();
    assert_eq!(read.status, "completed");
    let namespace = &r.h.service.namespace;
    let read_operation: Uuid = sqlx::query_scalar(
        "SELECT operation_id FROM playbook_effects WHERE namespace_id=$1 AND generation=$2
         AND run_id=$3 AND intent_id=$4 AND command_name='work.read' AND status='observed'",
    )
    .bind(namespace.namespace_id)
    .bind(namespace.generation)
    .bind(run)
    .bind(&read.id)
    .fetch_one(&r.h.pool().await)
    .await
    .unwrap();
    assert!(r.settled().is_empty());

    r.driver.stop().await.unwrap();
    r.driver = reopen_driver(&r.h).await;
    r.driver.recover().await.unwrap();
    *r.fake.checks.lock().unwrap() = (aq_delivery::ChecksState::Passed, vec![]);
    let poll = aq_role_settings::delivery::DeliveryLimits::default().github_poll_interval_ms;
    r.h.later(poll as i64);
    r.until("the original run completes delivery", |runs| {
        runs.iter()
            .any(|item| &item.id == run && item.outcome.as_deref() == Some("delivered"))
    })
    .await;
    assert_eq!(r.settled(), [("complete".into(), r.original.result_id)]);
    assert_eq!(r.pushes().len(), 1);
    assert_eq!(r.opened(), 1);
    assert_eq!(r.publications().await.len(), 1);
    assert_eq!(
        r.dispatched(r.original.result_id).await,
        [publication.operation]
    );
    let (settle_intent, settle_effect): (String, Uuid) = sqlx::query_as(
        "SELECT intent_id,operation_id FROM playbook_effects
         WHERE namespace_id=$1 AND generation=$2 AND run_id=$3
         AND command_name='work.complete' AND status='completed'",
    )
    .bind(namespace.namespace_id)
    .bind(namespace.generation)
    .bind(run)
    .fetch_one(&r.h.pool().await)
    .await
    .unwrap();
    println!(
        "delivery run={run} read_intent={} read_effect={read_operation} publication_effect={} settlement_intent={settle_intent} settlement_effect={settle_effect}",
        read.id, publication.operation
    );
    r.driver.stop().await.unwrap();
}

#[tokio::test]
async fn a_publication_receipted_after_a_transport_outage_opens_without_a_second_push() {
    use aq_delivery::retained_publication as publication;
    let r = opening().await;
    let repeat = aq_role_settings::delivery::DeliveryLimits::default().decision_repeat_ms as i64;
    *r.fake.publication_transport_lost.lock().unwrap() = true;
    r.fake.branch_head.lock().unwrap().clear();
    r.until("the first run loses the publication response", |runs| {
        runs.len() == 1 && runs[0].status == "completed"
    })
    .await;
    let publications = r.operations("branch.publish").await;
    assert_eq!(publications.len(), 1);
    let (original, status) = &publications[0];
    assert_eq!(status, "refused");
    assert_eq!(r.pushes().len(), 1);
    assert!(r.published_without_pull_request().await.is_none());

    // AQ Git's acknowledgment survived the lost response. A later journal
    // read records the receipt while the original host operation stays refused.
    *r.fake.publisher_receipt.lock().unwrap() = Some(*original);
    let pool = r.h.pool().await;
    let revision: String =
        sqlx::query_scalar("SELECT report_digest FROM profiled_result_reports WHERE report_id=$1")
            .bind(r.original.result_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let target = default_target();
    let identity = publication::identity(
        &pool,
        r.original.project_id,
        r.original.result_id,
        &revision,
        target.git.repository_id,
    )
    .await
    .unwrap();
    let delivery = Delivery::new(r.fake.clone(), r.fake.clone());
    let evidence = publication::reconcile(
        &pool,
        &delivery,
        &target,
        &identity,
        Uuid::new_v4(),
        *original,
        r.h.f.actor,
    )
    .await
    .unwrap();
    assert_eq!(evidence["observation"]["receipt"], "original_journal");
    assert_eq!(r.operations("branch.publish").await, publications);
    let wait = r.task_read().await;
    assert_eq!(
        wait["reason_code"], "published_without_pull_request",
        "{wait}"
    );
    assert!(
        wait["message"]
            .as_str()
            .unwrap()
            .contains(&original.to_string())
    );

    // A transient forge validation failure during replay cannot undo the
    // publication, even when its ref read is temporarily empty.
    *r.fake.open_validation_failed.lock().unwrap() = true;
    r.h.later(repeat);
    r.until(
        "the retry finishes with the forge validation failure",
        |runs| runs.len() == 2 && runs.iter().all(|run| run.status == "completed"),
    )
    .await;
    let output: Value = sqlx::query_scalar(
        "SELECT output FROM playbook_host_operations
         WHERE command_name='pull_request.open' AND subject_id=$1",
    )
    .bind(r.task.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(output, json!({"reason":"unreachable"}));
    assert!(r.published_without_pull_request().await.is_some());

    // The next delivery run opens the PR from the same publication.
    *r.fake.open_validation_failed.lock().unwrap() = false;
    *r.fake.branch_head.lock().unwrap() = oid('a');
    r.h.later(repeat);
    for _ in 0..80 {
        r.driver.quantum().await.unwrap();
        if r.checking().await.is_some() {
            break;
        }
    }
    assert!(r.checking().await.unwrap().contains("PR #7"));
    assert_eq!(r.opened(), 1);
    assert_eq!(r.pushes().len(), 1);
    assert_eq!(r.dispatched(r.original.result_id).await, [*original]);
    assert!(r.published_without_pull_request().await.is_none());
    r.driver.stop().await.unwrap();
}

/// Criteria 1 and 2 (and the recovery of criterion 3 on the ordinary timer):
/// the publication completes `published` after its run stopped waiting for it.
/// The next run of the same result reuses that publication without a second
/// push, opens exactly one pull request, waits for its checks (the task read
/// moves from `result_ready` to the check wait), merges it and completes the
/// task exactly once.
#[tokio::test]
async fn a_publication_completed_after_its_run_stopped_waiting_still_opens_one_pull_request() {
    let r = opening().await;
    let repeat = aq_role_settings::delivery::DeliveryLimits::default().decision_repeat_ms as i64;

    // The first run asks for the publication; the runner stalls before its first step.
    for _ in 0..40 {
        r.driver.quantum().await.unwrap();
        if !r.publications().await.is_empty() {
            break;
        }
    }
    *r.fake.stalled.lock().unwrap() = true;
    let first = r.publications().await;
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0].status, "running");
    // Its join waits for the publication only so long: the run takes its
    // `failed` edge and only finishes once the tracked operation ends.
    r.h.later(PUBLISH_JOIN_MS + 1);
    let runs = r
        .until("the first run stops waiting", |runs| {
            runs.len() == 1 && runs[0].step == "failed"
        })
        .await;
    let first_run = runs[0].id.clone();
    assert_eq!(r.effect(&first_run, "pull_request.open").await, None);

    // The runner recovers: the publication completes `published`, with no run waiting.
    *r.fake.stalled.lock().unwrap() = false;
    for _ in 0..40 {
        r.driver.quantum().await.unwrap();
        if r.operations("branch.publish").await[0].1 != "running" {
            break;
        }
    }
    let published = r.operations("branch.publish").await;
    assert_eq!(published[0], (first[0].operation, "published".into()));
    let ended = r.until("the first run finishes", |runs| {
        runs.iter()
            .any(|run| run.id == first_run && run.status == "completed")
    });
    let ended = ended.await;
    let ended = ended.iter().find(|run| run.id == first_run).unwrap();
    assert_eq!(ended.outcome.as_deref(), Some("failed"), "{ended:?}");
    assert_eq!(r.effect(&first_run, "pull_request.open").await, None);
    assert_eq!(r.pushes().len(), 1);
    assert_eq!(r.opened(), 0, "nothing opened the pull request");
    // The task read names the stage that has not run, with a stable reason code.
    let evidence = r.published_without_pull_request().await.unwrap();
    assert!(evidence.contains(&oid('a')), "{evidence}");
    assert!(
        evidence.contains(&first[0].operation.to_string()),
        "{evidence}"
    );
    let wait = r.task_read().await;
    assert_eq!(wait["code"], "result_ready", "{wait}");
    assert_eq!(wait["wake_condition"], "delivery_reconciliation", "{wait}");
    assert_eq!(
        wait["reason_code"], "published_without_pull_request",
        "{wait}"
    );
    assert!(
        wait["message"].as_str().unwrap().ends_with(&evidence),
        "{wait}"
    );

    // The ordinary timer announces the result again; that run reuses the
    // publication and opens the pull request. Checks are pending.
    r.h.later(repeat);
    for _ in 0..80 {
        r.driver.quantum().await.unwrap();
        if r.checking().await.is_some() {
            break;
        }
    }
    let checking = r.checking().await;
    assert!(
        checking.as_deref().is_some_and(|c| c.contains("PR #7")),
        "{checking:?}: {:?} {:?}",
        r.runs().await,
        r.publications().await
    );
    assert_eq!(r.published_without_pull_request().await, None);
    let wait = r.task_read().await;
    assert!(wait.get("reason_code").is_none(), "{wait}");
    assert!(
        wait["message"].as_str().unwrap().contains("PR #7"),
        "{wait}"
    );
    let publications = r.operations("branch.publish").await;
    assert!(publications.len() >= 2, "{publications:?}");
    for (operation, status) in &publications {
        assert_eq!(status, "published", "{operation}: {publications:?}");
    }
    assert_eq!(r.pushes().len(), 1, "no second push");
    assert_eq!(r.opened(), 1, "exactly one pull request");
    assert_eq!(r.operations("pull_request.open").await.len(), 1);

    // Checks pass: the run merges and completes the task once.
    *r.fake.checks.lock().unwrap() = (aq_delivery::ChecksState::Passed, vec![]);
    let poll = aq_role_settings::delivery::DeliveryLimits::default().github_poll_interval_ms;
    r.h.later(poll as i64);
    let runs = r
        .until("the run delivers", |runs| {
            runs.iter()
                .any(|run| run.outcome.as_deref() == Some("delivered"))
        })
        .await;
    // The settled claim is no longer pending.
    r.h.port.pending.lock().unwrap().clear();
    r.h.later(repeat);
    for _ in 0..3 {
        r.driver.quantum().await.unwrap();
    }
    let settled = r.settled();
    assert_eq!(settled, [("complete".into(), r.original.result_id)]);
    assert_eq!(r.pushes().len(), 1);
    assert_eq!(r.opened(), 1);
    let merges = (r.fake.log.lock().unwrap().iter())
        .filter(|l| l.starts_with("merge "))
        .count();
    assert_eq!(merges, 1);

    println!(
        "evidence: {}",
        json!({
            "task": r.task, "result": r.original.result_id,
            "late_publication": first[0].operation,
            "publications": publications.len(), "pushes": r.pushes().len(),
            "pull_requests_opened": r.opened(), "checking": checking,
            "settlements": settled.len(),
            "runs": runs.iter().map(|run| json!([run.id, run.outcome])).collect::<Vec<_>>(),
        })
    );
    r.driver.stop().await.unwrap();
}

/// Criterion 3: a result already published (the ba8ac577 shape) is re-driven
/// by any number of later requests without a second push or a second pull
/// request: each later `branch.publish` answers the retained publication and
/// each later `pull_request.open` finds the pull request already open.
#[tokio::test]
async fn repeated_requests_for_a_published_result_never_push_or_open_twice() {
    let (h, fake) = harness().await;
    let (task, _) = h.stopped(h.scope.project_id, "success");
    let input = json!({"task": task.to_string()});
    let branch = format!("refs/heads/aq/{task}");
    h.accepted("branch.publish", input.clone()).await;
    assert_eq!(h.pass().await, 1);
    for _ in 0..3 {
        let again = h.accepted("branch.publish", input.clone()).await;
        assert_eq!(h.pass().await, 1);
        let done = h.completions().await;
        let (operation, completion) = done.last().unwrap();
        assert_eq!(operation, &again);
        assert_eq!(
            completion,
            &json!({"outcome": "published", "output": {"head": oid('a')}})
        );
    }
    for _ in 0..2 {
        h.accepted("pull_request.open", input.clone()).await;
        assert_eq!(h.pass().await, 1);
        let done = h.completions().await;
        assert_eq!(
            done.last().unwrap().1,
            json!({"outcome": "opened", "output": {"number": 7, "url": "https://example.test/pr/7"}})
        );
    }
    let log = fake.log.lock().unwrap().clone();
    let pushes: Vec<_> = log.iter().filter(|l| l.starts_with("publish ")).collect();
    assert_eq!(pushes, [&format!("publish {branch} lease absent")]);
    assert_eq!(log.iter().filter(|l| l.starts_with("open ")).count(), 1);
}
