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

// Task 04507839: released retained results and inspection under a full work queue.
mod released;

// Task a74ce96e: merging green pull requests without a merge queue.
mod behind;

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
    opening_for(false).await
}

async fn opening_for(other: bool) -> Recovery {
    let (h, fake) = harness().await;
    let project = if other {
        sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) SELECT $2,revision,jsonb_set(binding,'{project_id}',to_jsonb($2::uuid)),validated_at_ms,binding_observation FROM project_execution_bindings WHERE project_id=$1")
            .bind(h.scope.project_id).bind(h.other_project)
            .execute(&h.pool().await).await.unwrap();
        h.other_project
    } else {
        h.scope.project_id
    };
    let (task, original) = h.stopped(project, "success");
    h.seed_publication_result(&identity(task, &original, &oid('a')))
        .await;
    super::dispatch::eligible(&h, &original).await;
    let driver = open_driver(&h).await;
    let draft = serde_json::from_str(OPENS).unwrap();
    let draft = if other {
        scheduling::with_scope_branch(draft)
    } else {
        draft
    };
    install_draft(&h, &driver, builtin::delivery(false), draft).await;
    Recovery {
        h,
        fake,
        driver,
        task,
        original,
    }
}

impl Recovery {
    // Simulate a retained result already in storage when the host starts. The
    // fixtures use immutable launch and retry rows, with no policy-era fields.
    async fn prior_launch(&self, hold_expired: bool, owner_retry: bool) {
        let previous = Uuid::new_v4();
        let attempt = self.original.attempt_id;
        let pool = self.h.pool().await;
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,kind,state,holds_task)
            SELECT $2,task_id,node_id,$3,$4,kind,state,false FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt).bind(previous).bind(Uuid::new_v4()).bind(Uuid::new_v4())
            .execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO profiled_launches
            SELECT (jsonb_populate_record(NULL::profiled_launches,to_jsonb(l)||
                jsonb_build_object('attempt_id',$2::uuid,'offer_expires_at_ms',l.offer_expires_at_ms-1))).*
            FROM profiled_launches l WHERE l.attempt_id=$1")
            .bind(attempt).bind(previous).execute(&mut *tx).await.unwrap();
        if hold_expired {
            sqlx::query("INSERT INTO profiled_auto_settlements(
                report_id,attempt_id,policy_actor,disposition,reason,evidence,created_at_ms,updated_at_ms)
                VALUES($1,$2,'aq.settlement.default-policy@1','rework_required','hold_expired',
                    '{\"decided_by\":\"playbook\",\"decision\":\"work.return\"}',1,1)")
                .bind(Uuid::new_v4()).bind(previous).execute(&mut *tx).await.unwrap();
        }
        if owner_retry {
            let prior = Pending {
                attempt_id: previous,
                ..self.original
            };
            self.h.record_owner_retry(&mut tx, &prior).await;
        }
        tx.commit().await.unwrap();
    }

    async fn assert_protected_hold(&self, reason: &str) {
        for _ in 0..40 {
            self.driver.quantum().await.unwrap();
            if self
                .publications()
                .await
                .iter()
                .any(|p| p.status == "refused")
            {
                break;
            }
        }
        assert_eq!(self.task_read().await["hold_reason"], reason);
        assert!(self.dispatched(self.original.result_id).await.is_empty());
        assert!(self.pushes().is_empty());
        assert!(self.settled().is_empty());
    }
}

#[tokio::test]
async fn owner_draft_holds_an_actorless_result_until_explicit_publication() {
    use aq_delivery::retained_publication;
    let r = opening().await;
    r.prior_launch(true, false).await;
    *r.fake.owner_draft.lock().unwrap() = true;
    r.assert_protected_hold(aq_delivery::result_guard::OWNER_DRAFT)
        .await;

    let pool = r.h.pool().await;
    let report = r.original.result_id;
    let revision: String =
        sqlx::query_scalar("SELECT report_digest FROM profiled_result_reports WHERE report_id=$1")
            .bind(report)
            .fetch_one(&pool)
            .await
            .unwrap();
    let identity = retained_publication::identity(
        &mut pool.acquire().await.unwrap(),
        r.original.project_id,
        report,
        &revision,
        Uuid::from_u128(1),
    )
    .await
    .unwrap();
    let receipt =
        retained_publication::authorize_redispatch(&pool, &identity, Uuid::new_v4(), r.h.f.actor)
            .await
            .unwrap();
    assert_eq!(receipt["hold_cleared"], true);
    assert_ne!(
        r.task_read().await["hold_reason"],
        aq_delivery::result_guard::OWNER_DRAFT
    );
    let publication = r.until_published(report).await;
    assert_eq!(r.dispatched(report).await, [publication.operation]);
    assert_eq!(r.pushes().len(), 1);
    r.driver.stop().await.unwrap();
}

/// Plan R9: an owner draft hold ends by itself. Every announcement asks the
/// forge again, so once the pull request is ready the same result is published
/// with no command from an owner. A forge that still shows the draft keeps it.
#[tokio::test]
async fn an_owner_draft_hold_ends_when_the_pull_request_is_ready() {
    let r = opening().await;
    let repeat = aq_role_settings::delivery::DeliveryLimits::default().decision_repeat_ms as i64;
    *r.fake.owner_draft.lock().unwrap() = true;
    r.assert_protected_hold(aq_delivery::result_guard::OWNER_DRAFT)
        .await;
    let pool = r.h.pool().await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_launches SET execution_spec=jsonb_set(execution_spec,'{task}',jsonb_build_object('workspace_id',$2::uuid)) WHERE attempt_id=$1")
        .bind(r.original.attempt_id).bind(r.original.workspace_id)
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let digest = || async {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT facts_digest FROM delivery_decisions WHERE result_id=$1 AND decision='held'",
        )
        .bind(r.original.result_id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    // Still a draft: announced again, held again, now under a digest.
    r.h.later(repeat + 1);
    for _ in 0..40 {
        r.driver.quantum().await.unwrap();
    }
    assert!(digest().await.is_some_and(|d| !d.is_empty()));
    let wait = r.task_read().await;
    assert_eq!(wait["hold_reason"], aq_delivery::result_guard::OWNER_DRAFT);
    assert_eq!(wait["wake_condition"], "pull_request_ready_for_review");
    assert!(r.pushes().is_empty());

    *r.fake.owner_draft.lock().unwrap() = false;
    r.h.later(repeat + 1);
    let mut published = false;
    for _ in 0..40 {
        r.driver.quantum().await.unwrap();
        published = !r.pushes().is_empty();
        if published {
            break;
        }
    }
    assert!(published, "{:?}", r.task_read().await);
    assert_eq!(r.dispatched(r.original.result_id).await.len(), 1);
    r.driver.stop().await.unwrap();
}

/// Plan R9: tasks 581b4ab2 and 3924b7cf were held `owner_draft` on the draft
/// AQ itself had opened for their agents' check runs. That draft is not an
/// owner's, and it ends such a hold; any other draft still holds.
#[tokio::test]
async fn aqs_own_check_run_draft_is_no_owner_hold() {
    use aq_delivery::result_guard::{OWNER_DRAFT, hold_if_protected};
    let r = opening().await;
    let pool = r.h.pool().await;
    let mut db = pool.acquire().await.unwrap();
    *r.fake.owner_draft.lock().unwrap() = true;
    let delivery = aq_delivery::commands::Delivery::new(r.fake.clone(), r.fake.clone());
    let target = default_target();
    let scope = (r.task, r.original.attempt_id, r.original.result_id);
    let forge = Some((&delivery, &target));
    let held = hold_if_protected(&mut db, scope, forge, r.h.clock()).await;
    assert_eq!(held.unwrap(), Some(OWNER_DRAFT));
    sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,checks_draft,updated_at_ms)
        VALUES($1,7,'https://example.test/pr/7','open','mergeable','failed',TRUE,$2)")
        .bind(r.task).bind(r.h.clock()).execute(&mut *db).await.unwrap();
    let held = hold_if_protected(&mut db, scope, forge, r.h.clock()).await;
    assert_eq!(held.unwrap(), None);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_decisions WHERE task_id=$1")
        .bind(r.task)
        .fetch_one(&mut *db)
        .await
        .unwrap();
    assert_eq!(left, 0, "the recorded hold ended");
    drop(db);
    r.driver.stop().await.unwrap();
}

#[tokio::test]
async fn legacy_unattributed_retry_is_held_on_a_ready_pr() {
    let r = opening().await;
    r.prior_launch(false, false).await;
    r.assert_protected_hold(aq_delivery::result_guard::ACTORLESS_LINEAGE)
        .await;
    r.driver.stop().await.unwrap();
}

#[tokio::test]
async fn owner_started_retry_publishes_on_a_ready_pr() {
    let r = opening().await;
    r.prior_launch(true, true).await;
    sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,updated_at_ms)
        VALUES($1,7,'https://example.test/pr/7','open','mergeable','none',$2)")
        .bind(r.task).bind(r.h.clock())
        .execute(&r.h.pool().await).await.unwrap();
    let publication = r.until_published(r.original.result_id).await;
    assert_eq!(
        r.dispatched(r.original.result_id).await,
        [publication.operation]
    );
    assert_eq!(r.pushes().len(), 1);
    r.driver.stop().await.unwrap();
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
    let mut r = opening().await;
    super::super::lfs_publication::retain_fixture(&r.h.pool().await, r.original.attempt_id, r.task)
        .await;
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

    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_attempts")
        .fetch_one(&r.h.pool().await)
        .await
        .unwrap();
    r.driver.stop().await.unwrap();
    r.driver = reopen_driver(&r.h).await;
    r.driver.recover().await.unwrap();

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
        &mut pool.acquire().await.unwrap(),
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
    *r.fake.checks.lock().unwrap() = (aq_delivery::ChecksState::Passed, vec![]);
    r.h.later(aq_role_settings::delivery::DeliveryLimits::default().github_poll_interval_ms as i64);
    r.until("the recovered asset result settles once", |runs| {
        runs.iter()
            .any(|run| run.outcome.as_deref() == Some("delivered"))
    })
    .await;
    assert_eq!(r.settled(), [("complete".into(), r.original.result_id)]);
    assert_eq!(r.opened(), 1);
    assert_eq!(r.pushes().len(), 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM execution_attempts")
            .fetch_one(&pool)
            .await
            .unwrap(),
        attempts
    );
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

/// Both projects have an active delivery binding. Only the non-home project
/// has a result. Each operation's event completes a join without starting
/// another run, including a publication queued before the marker was added.
#[cfg(feature = "scoped_playbooks")]
#[tokio::test]
async fn scoped_delivery_completion_reaches_only_the_originating_projects_joins() {
    for legacy in [false, true] {
        let r = opening_for(true).await;
        let pool = r.h.pool().await;
        let project = r.h.other_project;
        *r.fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);
        for _ in 0..40 {
            r.driver.quantum().await.unwrap();
            if !r.publications().await.is_empty() {
                break;
            }
        }
        let publications = r.publications().await;
        assert_eq!(publications.len(), 1, "{:?}", r.runs().await);
        let publication = &publications[0];
        assert_eq!(publication.status, "running");
        assert_eq!(publication.request["_aq_project_id"], json!(project));
        if legacy {
            sqlx::query("UPDATE playbook_host_operations SET request=request-'_aq_project_id' WHERE operation_id=$1")
                .bind(publication.operation).execute(&pool).await.unwrap();
        }

        let runs = r
            .until("the non-home project delivers", |runs| {
                runs.len() == 1 && runs[0].outcome.as_deref() == Some("delivered")
            })
            .await;
        assert_eq!(runs[0].id, publication.run);
        r.h.port.pending.lock().unwrap().clear();
        for _ in 0..3 {
            r.driver.quantum().await.unwrap();
        }
        assert_eq!(r.runs().await.len(), 1);
        assert_eq!(r.pushes().len(), 1);
        assert_eq!(r.opened(), 1);
        assert_eq!(r.settled(), [("complete".into(), r.original.result_id)]);
        for command in [
            "branch.publish",
            "pull_request.open",
            "pull_request.await_checks",
            "pull_request.merge",
        ] {
            assert_eq!(r.operations(command).await.len(), 1, "{command}");
        }
        let receipts: Vec<Value> = sqlx::query_scalar("SELECT engine_receipt FROM playbook_outbox WHERE namespace_id=$1 AND status='engine_accepted' AND fanout_complete ORDER BY sequence")
            .bind(r.h.service.namespace.namespace_id).fetch_all(&pool).await.unwrap();
        assert_eq!(receipts.len(), 5, "{receipts:?}");
        assert_eq!(receipts[0]["runs"], json!([publication.run]));
        for receipt in &receipts[1..] {
            assert_eq!(receipt["project_id"], json!(project));
            assert_eq!(receipt["destinations"], 0);
            assert_eq!(receipt["runs"], json!([]));
        }
        r.driver.stop().await.unwrap();
    }
}

/// Move publication and its join to a child. Both return operation_pending
/// on timeout, leaving the reannouncement decision to ordinary policy.
#[cfg(feature = "scoped_playbooks")]
async fn with_publish_child(h: &D) {
    let source = builtin::delivery(false);
    let catalog = request::pinned_catalog(&source).unwrap();
    let mut parent = draft::Workspace {
        markdown: source.purpose.clone(),
        record: request::engine_record(&source, "delivery-completion"),
        catalog: request::catalog_for(&source, &catalog).unwrap(),
        facts: BTreeMap::new(),
        draft: scheduling::with_scope_branch(serde_json::from_str(OPENS).unwrap()),
    };
    let mut child = parent.clone();
    child.record = draft::child_record(&parent.record, "publish");
    child.draft["triggers"] = json!([]);
    child.draft["entries"]["main"]["start"] = json!("publish");
    child.draft["entries"]["main"]["outcomes"] = json!({
        "published":{"type":"null"}, "failed":{"type":"null"}
    });
    child.draft["steps"]
        .as_object_mut()
        .unwrap()
        .retain(|key, _| matches!(key.as_str(), "publish" | "await_publish" | "failed"));
    child.draft["steps"]["published"] = child.draft["steps"]["failed"].clone();
    child.draft["steps"]["published"]["op"]["outcome"] = json!("published");
    child.draft["steps"]["await_publish"]["edges"] = json!({
        "completed":"published", "timeout":"operation_pending", "no_match":"failed"
    });
    for ws in [&mut child, &mut parent] {
        ws.draft["entries"]["main"]["outcomes"]["operation_pending"] = json!({"type":"null"});
        ws.draft["steps"]["operation_pending"] = ws.draft["steps"]["failed"].clone();
        ws.draft["steps"]["operation_pending"]["op"]["outcome"] = json!("operation_pending");
    }
    let child = draft::seal(&child).unwrap();
    let mut child_source = source.clone();
    child_source.id = "delivery.publish".into();
    child_source.binding = child.content.playbook.id.clone();
    save(h, child_source, &child).await;
    parent
        .record
        .callables
        .insert("publish".into(), draft::callable(&child));
    parent.draft["steps"]
        .as_object_mut()
        .unwrap()
        .remove("await_publish");
    parent.draft["steps"]["merge"]["op"]["input"]["fields"]["expected_head_sha"] =
        json!({"op":"ref","root":"facts_of","path":["facts","head"]});
    parent.draft["steps"]["publish"] = json!({
        "op":{"kind":"call","dependency":"publish","entry":"main","mode":"wait",
              "bind":"answer","input":{"op":"ref","root":"input","path":[]}},
        "edges":{"published":"open","operation_pending":"operation_pending","failed":"failed","cancelled":"failed"},
        "on_error":"failed"
    });
    save(h, source, &draft::seal(&parent).unwrap()).await;
}

#[cfg(feature = "scoped_playbooks")]
#[tokio::test]
async fn scoped_delivery_completion_settles_only_the_exact_lost_receipt_after_timeout() {
    let r = opening_for(true).await;
    with_publish_child(&r.h).await;
    let pool = r.h.pool().await;
    let home = r.h.scope.project_id;
    for _ in 0..40 {
        r.driver.quantum().await.unwrap();
        if !r.publications().await.is_empty() {
            break;
        }
    }
    let first = r.publications().await;
    assert_eq!(first.len(), 1, "{:?}", r.runs().await);
    let publication = &first[0];
    assert_eq!(publication.status, "running");
    // Reproduce the old collector assigning its own home project. The
    // engine accepts the real sealed event there with zero destinations.
    sqlx::query("UPDATE playbook_host_operations SET request=jsonb_set(request,'{_aq_project_id}',to_jsonb($2::uuid)) WHERE operation_id=$1")
        .bind(publication.operation).bind(home).execute(&pool).await.unwrap();
    for _ in 0..6 {
        r.driver.quantum().await.unwrap();
    }
    let (event,receipt): (Uuid,Value) = sqlx::query_as("SELECT event_id,engine_receipt FROM playbook_outbox WHERE namespace_id=$1 AND status='engine_accepted' AND fanout_complete AND NOT (engine_receipt ? 'result_ready')")
        .bind(r.h.service.namespace.namespace_id).fetch_one(&pool).await.unwrap();
    assert_eq!(receipt["project_id"], json!(home));
    assert_eq!(receipt["destinations"], 0);
    let published = r.publications().await;
    assert_eq!(published[0].status, "published");
    let child = &publication.run;
    let runs = r
        .until("child waiting on lost completion", |runs| {
            runs.iter()
                .any(|v| &v.id == child && v.step == "await_publish" && v.status == "waiting")
        })
        .await;
    let parent = &runs.iter().find(|v| &v.id == child).unwrap().root;
    assert_ne!(parent, child);
    r.h.later(PUBLISH_JOIN_MS + 1);
    let finishing = |runs: &[RunView]| {
        runs.iter()
            .any(|v| &v.id == child && v.status == "finishing" && v.step == "operation_pending")
            && runs
                .iter()
                .any(|v| &v.id == parent && v.status == "waiting" && v.step == "publish")
    };
    r.until("join times out", finishing).await;
    let still_waiting = async || {
        for _ in 0..4 {
            r.driver.quantum().await.unwrap();
        }
        assert!(finishing(&r.runs().await));
        assert_eq!(
            r.effect(child, "branch.publish").await.as_deref(),
            Some("unknown")
        );
        assert_eq!(r.opened(), 0);
        assert!(r.settled().is_empty());
    };
    // Refuse explicit foreign provenance, even with an authentic event.
    still_waiting().await;
    // Legacy records have no marker, but a different retained answer
    // cannot borrow this event's valid seal.
    sqlx::query("UPDATE playbook_host_operations SET request=request-'_aq_project_id',output=$2 WHERE operation_id=$1")
        .bind(publication.operation).bind(json!({"head":oid('b')})).execute(&pool).await.unwrap();
    still_waiting().await;
    sqlx::query("UPDATE playbook_host_operations SET output=$2 WHERE operation_id=$1")
        .bind(publication.operation)
        .bind(&published[0].output)
        .execute(&pool)
        .await
        .unwrap();
    let input: String =
        sqlx::query_scalar("SELECT input_digest FROM playbook_effects WHERE operation_id=$1")
            .bind(publication.operation)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "UPDATE playbook_effects SET input_digest=command_fingerprint WHERE operation_id=$1",
    )
    .bind(publication.operation)
    .execute(&pool)
    .await
    .unwrap();
    still_waiting().await;
    sqlx::query("UPDATE playbook_effects SET input_digest=$2 WHERE operation_id=$1")
        .bind(publication.operation)
        .bind(input)
        .execute(&pool)
        .await
        .unwrap();
    let flip = "UPDATE playbook_outbox SET ciphertext=set_byte(ciphertext,0,get_byte(ciphertext,0) # 1) WHERE event_id=$1";
    sqlx::query(flip).bind(event).execute(&pool).await.unwrap();
    still_waiting().await;
    sqlx::query(flip).bind(event).execute(&pool).await.unwrap();
    // A nonzero fanout or any admitted run rules out this repair.
    for changed in [json!({"destinations":1}), json!({"runs":[parent]})] {
        sqlx::query(
            "UPDATE playbook_outbox SET engine_receipt=$2::jsonb || $3::jsonb WHERE event_id=$1",
        )
        .bind(event)
        .bind(&receipt)
        .bind(changed)
        .execute(&pool)
        .await
        .unwrap();
        still_waiting().await;
    }
    sqlx::query("UPDATE playbook_outbox SET engine_receipt=$2 WHERE event_id=$1")
        .bind(event)
        .bind(&receipt)
        .execute(&pool)
        .await
        .unwrap();
    r.until(
        "effect settled without replacing either timeout result",
        |runs| {
            [child, parent].iter().all(|id| {
                runs.iter().any(|v| {
                    &v.id == *id
                        && v.status == "completed"
                        && v.outcome.as_deref() == Some("operation_pending")
                })
            })
        },
    )
    .await;
    assert_eq!(
        r.effect(child, "branch.publish").await.as_deref(),
        Some("completed")
    );
    assert_eq!(r.pushes().len(), 1);
    assert_eq!(r.opened(), 0);
    assert!(r.settled().is_empty());
    assert_eq!(r.outbox_rows().await, 2, "no second completion event");

    // Only the ordinary result timer may ask policy to deliver again.
    let repeat = aq_role_settings::delivery::DeliveryLimits::default().decision_repeat_ms;
    r.h.later(repeat as i64);
    for _ in 0..80 {
        r.driver.quantum().await.unwrap();
        if r.checking().await.is_some() {
            break;
        }
    }
    assert!(r.checking().await.is_some(), "{:?}", r.runs().await);
    let announcements = r.announced().await;
    assert_eq!(announcements.len(), 2);
    assert_eq!(announcements[0].0, announcements[1].0);
    assert_eq!(r.pushes().len(), 1);
    assert_eq!(r.opened(), 1);
    assert_eq!(r.operations("pull_request.open").await.len(), 1);
    assert!(r.operations("pull_request.merge").await.is_empty());
    assert!(r.settled().is_empty());
    r.driver.stop().await.unwrap();
}

/// Task 22a14ccd: the checks of a published, open, non-draft pull request
/// pass after the run that asked for them stopped waiting (its join timed
/// out while the operation runner was behind). The wait completes `passed`
/// with no run waiting on it; delivery must still go on to the merge and
/// leave no publication operation in flight.
#[tokio::test]
async fn checks_passed_after_their_run_stopped_waiting_still_merge() {
    let r = opening().await;
    let repeat = aq_role_settings::delivery::DeliveryLimits::default().decision_repeat_ms as i64;
    for _ in 0..80 {
        r.driver.quantum().await.unwrap();
        if r.checking().await.is_some() {
            break;
        }
    }
    assert!(r.checking().await.is_some(), "{:?}", r.runs().await);
    let waits = r.operations("pull_request.await_checks").await;
    assert_eq!(waits.len(), 1, "{waits:?}");
    assert_eq!(waits[0].1, "running");
    let first_run = r.runs().await[0].id.clone();

    // The runner falls behind; the run's checks join times out.
    *r.fake.stalled.lock().unwrap() = true;
    r.h.later(CHECKS_JOIN_MS + 1);
    r.until("the first run stops waiting for its checks", |runs| {
        runs.iter()
            .any(|run| run.id == first_run && run.step == "failed")
    })
    .await;

    // The checks are green; the runner recovers and the wait answers `passed`.
    *r.fake.checks.lock().unwrap() = (aq_delivery::ChecksState::Passed, vec![]);
    *r.fake.stalled.lock().unwrap() = false;
    let poll = aq_role_settings::delivery::DeliveryLimits::default().github_poll_interval_ms;
    r.h.later(poll as i64);
    for _ in 0..40 {
        r.driver.quantum().await.unwrap();
        if r.operations("pull_request.await_checks").await[0].1 != "running" {
            break;
        }
    }
    let waits = r.operations("pull_request.await_checks").await;
    assert_eq!(waits[0].1, "passed", "{waits:?}");

    // Delivery goes on by itself: the result is announced again and merged.
    r.h.later(repeat);
    let mut merged = false;
    for _ in 0..20 {
        for _ in 0..10 {
            r.driver.quantum().await.unwrap();
        }
        merged = (r.fake.log.lock().unwrap().iter()).any(|l| l.starts_with("merge "));
        if merged {
            break;
        }
        r.h.later(poll as i64);
    }
    let pool = r.h.pool().await;
    let in_flight = aq_delivery::retained_publication::in_flight_operation(
        &mut pool.acquire().await.unwrap(),
        r.original.result_id,
        None,
    )
    .await
    .unwrap();
    assert!(
        merged,
        "no merge: runs {:?}; operations {:?} {:?} {:?}; in flight {in_flight:?}",
        r.runs().await,
        r.operations("branch.publish").await,
        r.operations("pull_request.await_checks").await,
        r.operations("pull_request.merge").await,
    );
    r.driver.stop().await.unwrap();
}

/// The checks join's deadline in [`OPENS`].
const CHECKS_JOIN_MS: i64 = 1_860_000;

/// Task 22a14ccd: the checks of a published, open, non-draft pull request
/// pass only after the wait reached its own deadline (`timeout`). The result
/// is announced again and the next run's wait passes and merges.
#[tokio::test]
async fn checks_passed_after_their_wait_timed_out_still_merge() {
    let r = opening().await;
    let repeat = aq_role_settings::delivery::DeliveryLimits::default().decision_repeat_ms as i64;
    let poll = aq_role_settings::delivery::DeliveryLimits::default().github_poll_interval_ms;
    for _ in 0..80 {
        r.driver.quantum().await.unwrap();
        if r.checking().await.is_some() {
            break;
        }
    }
    let first_run = r.runs().await[0].id.clone();
    r.h.later(1_800_000 + poll as i64);
    r.until("the first run ends", |runs| {
        runs.iter()
            .any(|run| run.id == first_run && run.status == "completed")
    })
    .await;
    let waits = r.operations("pull_request.await_checks").await;
    assert_eq!(waits[0].1, "timeout", "{waits:?}");
    *r.fake.checks.lock().unwrap() = (aq_delivery::ChecksState::Passed, vec![]);
    r.h.later(repeat);
    let mut merged = false;
    for _ in 0..20 {
        for _ in 0..10 {
            r.driver.quantum().await.unwrap();
        }
        merged = (r.fake.log.lock().unwrap().iter()).any(|l| l.starts_with("merge "));
        if merged {
            break;
        }
        r.h.later(poll as i64);
    }
    assert!(
        merged,
        "no merge: runs {:?}; operations {:?} {:?} {:?}",
        r.runs().await,
        r.operations("branch.publish").await,
        r.operations("pull_request.await_checks").await,
        r.operations("pull_request.merge").await,
    );
    r.driver.stop().await.unwrap();
}

/// Task 22a14ccd: the task's own agent ran its checks (P34) before it stopped:
/// its run published the task branch at the result head, opened a draft
/// pull request and waited for its checks. Delivery of the result must still
/// mark the pull request ready, wait for the checks and merge it.
#[tokio::test]
async fn a_result_after_its_agents_check_run_merges_its_pull_request() {
    let r = opening().await;
    let poll = aq_role_settings::delivery::DeliveryLimits::default().github_poll_interval_ms;
    let pool = r.h.pool().await;
    let namespace = r.h.service.namespace.namespace_id;
    for (command, status, output) in [
        ("branch.publish", "published", json!({"head": oid('a')})),
        (
            "pull_request.open",
            "opened",
            json!({"number": 7, "url": "https://example.test/pr/7"}),
        ),
        ("pull_request.await_checks", "passed", json!({})),
    ] {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO playbook_host_operations
             (operation_id,namespace_id,generation,intent_id,command_name,subject_id,
              subject_revision,request,status,output,created_at_ms,completed_at_ms)
             VALUES($1,$2,1,$3,$4,$5,0,$6,$7,$8,$9,$9)",
        )
        .bind(id)
        .bind(namespace)
        .bind(id.to_string())
        .bind(command)
        .bind(r.task.to_string())
        .bind(json!({"command": command, "task": r.task.to_string(),
            "project": r.original.project_id.to_string(),
            "started_by_task": r.task.to_string(), "pull_request": 7}))
        .bind(status)
        .bind(output)
        .bind(r.h.clock())
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,checks_head,checks_draft,updated_at_ms)
        VALUES($1,7,'https://example.test/pr/7','open','mergeable','passed',$2,TRUE,$3)")
        .bind(r.task).bind(oid('a')).bind(r.h.clock())
        .execute(&pool).await.unwrap();
    *r.fake.owner_draft.lock().unwrap() = true;
    *r.fake.checks.lock().unwrap() = (aq_delivery::ChecksState::Passed, vec![]);
    let mut merged = false;
    for _ in 0..20 {
        for _ in 0..10 {
            r.driver.quantum().await.unwrap();
        }
        merged = (r.fake.log.lock().unwrap().iter()).any(|l| l.starts_with("merge "));
        if merged {
            break;
        }
        r.h.later(poll as i64);
    }
    let log = r.fake.log.lock().unwrap().clone();
    assert!(
        merged,
        "no merge: runs {:?}; operations {:?} {:?} {:?} {:?}; log {:?}; wait {}",
        r.runs().await,
        r.operations("branch.publish").await,
        r.operations("pull_request.open").await,
        r.operations("pull_request.await_checks").await,
        r.operations("pull_request.merge").await,
        log,
        r.task_read().await,
    );
    r.driver.stop().await.unwrap();
}

/// The repository refresh slot of the test target, held by another session,
/// as by a delivery step of another driver whose transaction still runs.
async fn hold_refresh_slot(pool: &sqlx::PgPool) -> sqlx::PgConnection {
    // Detached: a pooled connection keeps its session lock when it is returned.
    let mut holder = pool.acquire().await.unwrap().detach();
    let key = format!("aq.delivery.refresh/{}", Uuid::from_u128(1));
    sqlx::query("SELECT pg_advisory_lock(hashtextextended($1,0))")
        .bind(&key)
        .execute(&mut holder)
        .await
        .unwrap();
    holder
}

/// Task 22a14ccd: production, 2026-12-24 (#1098, #1099, #1100): a published,
/// open, non-draft pull request with every required check green stayed out
/// of the merge queue with its check wait running (`publication_in_flight`)
/// and no delivery decision. A wait that found the repository's refresh slot
/// taken returned before it looked at the pull request, so a contended slot
/// kept a green wait running. It must still pass and go on to the merge.
#[tokio::test]
async fn green_checks_pass_while_another_step_holds_the_refresh_slot() {
    let r = opening().await;
    let poll = aq_role_settings::delivery::DeliveryLimits::default().github_poll_interval_ms;
    for _ in 0..80 {
        r.driver.quantum().await.unwrap();
        if r.checking().await.is_some() {
            break;
        }
    }
    let waits = r.operations("pull_request.await_checks").await;
    assert_eq!(waits.len(), 1, "{waits:?}");
    assert_eq!(waits[0].1, "running");

    *r.fake.checks.lock().unwrap() = (aq_delivery::ChecksState::Passed, vec![]);
    let pool = r.h.pool().await;
    let holder = hold_refresh_slot(&pool).await;
    for _ in 0..5 {
        r.h.later(poll as i64);
        for _ in 0..4 {
            r.driver.quantum().await.unwrap();
        }
        if r.operations("pull_request.await_checks").await[0].1 != "running" {
            break;
        }
    }
    let waits = r.operations("pull_request.await_checks").await;
    assert_eq!(waits[0].1, "passed", "{waits:?}");
    let log = r.fake.log.lock().unwrap().clone();
    assert!(
        !log.iter().any(|l| l.starts_with("update-branch ")),
        "{log:?}"
    );
    sqlx::Connection::close(holder).await.unwrap();

    let mut merged = false;
    for _ in 0..20 {
        for _ in 0..10 {
            r.driver.quantum().await.unwrap();
        }
        merged = (r.fake.log.lock().unwrap().iter()).any(|l| l.starts_with("merge "));
        if merged {
            break;
        }
        r.h.later(poll as i64);
    }
    let in_flight = aq_delivery::retained_publication::in_flight_operation(
        &mut pool.acquire().await.unwrap(),
        r.original.result_id,
        None,
    )
    .await
    .unwrap();
    assert!(
        merged,
        "no merge: runs {:?}; operations {:?} {:?}; in flight {in_flight:?}",
        r.runs().await,
        r.operations("pull_request.await_checks").await,
        r.operations("pull_request.merge").await,
    );
    assert_eq!(in_flight, None);
    r.driver.stop().await.unwrap();
}

/// Task 22a14ccd: a wait whose checks never settle reaches its own deadline
/// while another step holds the repository's refresh slot. It answers
/// `timeout` instead of running on for as long as the slot is contended.
#[tokio::test]
async fn a_wait_past_its_deadline_times_out_while_the_refresh_slot_is_held() {
    let r = opening().await;
    let poll = aq_role_settings::delivery::DeliveryLimits::default().github_poll_interval_ms;
    for _ in 0..80 {
        r.driver.quantum().await.unwrap();
        if r.checking().await.is_some() {
            break;
        }
    }
    assert_eq!(
        r.operations("pull_request.await_checks").await[0].1,
        "running"
    );
    let pool = r.h.pool().await;
    let holder = hold_refresh_slot(&pool).await;
    r.h.later(1_800_000 + poll as i64);
    for _ in 0..20 {
        r.driver.quantum().await.unwrap();
        if r.operations("pull_request.await_checks").await[0].1 != "running" {
            break;
        }
    }
    let waits = r.operations("pull_request.await_checks").await;
    assert_eq!(waits[0].1, "timeout", "{waits:?}");
    sqlx::Connection::close(holder).await.unwrap();
    r.driver.stop().await.unwrap();
}
