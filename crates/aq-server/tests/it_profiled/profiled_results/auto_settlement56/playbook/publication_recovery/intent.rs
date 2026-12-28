//! Task 118ca164. Live 2026-12 (worker task cd1a4561, result 666b3b3d): the
//! first dispatch of a result stopped in aq-git at its pre-dispatch intent.
//! Six later publications were refused as `reconciliation_required`, the
//! result was held as `publication_stuck`, and the supervisor's
//! reconciliation bound the latest operation, which had no aq-git journal.
//! Only an operator's replay of the original aq-git request completed it, and
//! even then no pull request was opened until the operator made one.
use super::*;

impl Case {
    /// The result's own fenced dispatch, still at aq-git's pre-dispatch intent,
    /// after `earlier` refused publications that never reached aq-git.
    async fn intent(&self, earlier: usize) -> Uuid {
        self.journal.absent_by_default.store(true, Ordering::SeqCst);
        let dispatch = self.dispatch().await;
        self.journal.set(dispatch, "intent");
        for _ in 0..earlier {
            self.original().await;
        }
        dispatch
    }
    /// `pull_request.open` of the task, through the host's step, as delivery runs it.
    async fn open_pull_request(&self) -> aq_delivery::commands::Completion {
        let known: Option<i64> =
            sqlx::query_scalar("SELECT number FROM delivery_pull_requests WHERE task_id=$1")
                .bind(self.id.task_id)
                .fetch_optional(&self.pool)
                .await
                .unwrap();
        let request = json!({"command":"pull_request.open","project":self.id.project_id,
            "task":self.id.task_id,"title":"AQ task","body":"result","pull_request":known});
        let mut db = self.pool.acquire().await.unwrap();
        aq_delivery::commands::run_step(
            &self.pool,
            &mut db,
            aq_delivery::commands::DeliveryRuntime {
                service: Some(&self.delivery),
                target: Some(&self.target),
            },
            FrozenCommand::new(Uuid::new_v4(), "pull_request.open", &request),
            NOW as i64,
        )
        .await
        .unwrap()
        .unwrap()
    }
    /// Ordinary delivery after the publication: one pull request, opened once.
    async fn delivers_one_pull_request(&self) {
        // GitHub independently holds the exact commit on the task branch.
        *self.forge.branch.lock().unwrap() = Some(Some(self.id.head.clone()));
        for _ in 0..2 {
            let opened = self.open_pull_request().await;
            assert_eq!(opened.outcome, "opened", "{:?}", opened.output);
            assert_eq!(opened.output["number"], 1);
        }
        assert_eq!(self.forge.opened.lock().unwrap().len(), 1);
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM delivery_pull_requests WHERE task_id=$1")
                .bind(self.id.task_id)
                .fetch_one(&self.pool)
                .await
                .unwrap();
        assert_eq!(rows, 1);
    }
    async fn redispatches(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM retained_publication_redispatches WHERE report_id=$1",
        )
        .bind(self.id.report_id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
    /// The original aq-git request, resent once: same operation, no lease, exact commit.
    fn resumed_once(&self, dispatch: Uuid) {
        assert_eq!(
            self.pushes(),
            [(dispatch, None, Some(self.id.head.clone()))],
            "the original operation UUID, recorded lease and exact source"
        );
    }
}

#[tokio::test]
async fn a_bound_pre_dispatch_intent_among_absent_journals_is_resumed_once_and_opens_one_pull_request()
 {
    let c = Box::pin(Case::new()).await;
    let dispatch = c.intent(4).await;
    // The host's own delivery step for a later announcement of the result.
    let step = c.duplicate().await;
    retainable(&step);
    assert_eq!(step.outcome, "published");
    assert_eq!(step.output, json!({"head": c.id.head}));
    c.resumed_once(dispatch);
    let receipt = &c.recoveries().await[0];
    assert_eq!(receipt["publisher"]["phase"], "intent");
    assert_eq!(receipt["dispatch"]["operation_id"], json!(dispatch));
    assert_eq!(receipt["dispatch"]["resumed"], true);
    assert_eq!(receipt["dispatch"]["intent"]["phase"], "intent");
    assert_eq!(receipt["dispatch"]["journal"]["published"], true);
    assert_eq!(
        receipt["dispatch"]["journal"]["receipt"]["outcome"],
        "applied"
    );
    assert_eq!(receipt["observation"]["state"], "published");
    assert_eq!(receipt["observation"]["receipt"], "original_journal");
    assert_eq!(c.redispatches().await, 0, "no new publication operation");
    assert_eq!(c.journal.reads.load(Ordering::SeqCst), 0);
    // A later run reuses the receipt: no second push, no further observation.
    assert_eq!(c.duplicate().await.outcome, "published");
    assert_eq!(c.recoveries().await.len(), 1);
    c.resumed_once(dispatch);
    assert_eq!(c.decision().await, None);
    c.delivers_one_pull_request().await;
    assert!(
        c.env.holds_task().await,
        "publication does not release or accept"
    );
}

#[tokio::test]
async fn a_forge_descendant_settles_reconciliation_without_resuming_the_intent() {
    let c = Box::pin(Case::new()).await;
    c.refusal_limit(1).await;
    let dispatch = c.intent(2).await;
    c.journal.unavailable.store(true, Ordering::SeqCst);
    let (refused, latest) = c.duplicate_with_id().await;
    assert_eq!(refused.diagnostic, Some("reconciliation_required"));
    assert_eq!(
        c.decision().await.unwrap().1.as_deref(),
        Some("publication_stuck")
    );
    c.journal.unavailable.store(false, Ordering::SeqCst);

    let head = "e".repeat(40);
    *c.forge.branch.lock().unwrap() = Some(Some(head.clone()));
    *c.forge.ancestry.lock().unwrap() = Some((c.id.head.clone(), head.clone()));
    let receipt = c.recover(Uuid::new_v4(), latest).await.unwrap();
    assert_eq!(receipt["observation"]["state"], "published");
    assert_eq!(receipt["observation"]["head"], c.id.head);
    assert_eq!(receipt["observation"]["observed_head"], head);
    assert_eq!(receipt["observation"]["ahead_by"], 1);
    assert_eq!(
        receipt["observation"]["receipt"],
        "forge_branch_contains_result"
    );
    assert_eq!(receipt["hold_cleared"], true);
    assert_eq!(c.decision().await, None);
    assert_eq!(c.journal.journals.lock().unwrap()[&dispatch], "intent");
    assert_eq!(c.duplicate().await.outcome, "published");
    assert!(c.pushes().is_empty());
    assert!(c.env.holds_task().await);
}

/// The original case: the result is already held when aq-git can be read
/// again, and the supervisor's reconciliation binds the latest operation.
#[tokio::test]
async fn the_supervisor_resumes_a_held_results_intent_lifts_the_hold_and_delivery_goes_on() {
    let c = Box::pin(Case::new()).await;
    c.refusal_limit(1).await;
    let dispatch = c.intent(2).await;
    c.journal.unavailable.store(true, Ordering::SeqCst);
    let (refused, latest) = c.duplicate_with_id().await;
    assert_eq!(refused.diagnostic, Some("reconciliation_required"));
    assert_eq!(
        c.decision().await,
        Some(("held".into(), Some("publication_stuck".into())))
    );
    assert!(c.pushes().is_empty());
    c.journal.unavailable.store(false, Ordering::SeqCst);

    // `result.publication.reconcile` as the supervisor's follow-through sends it.
    let operation = Uuid::new_v4();
    let receipt = c.recover(operation, latest).await.unwrap();
    assert_eq!(receipt["publisher"]["state"], "absent");
    assert_eq!(receipt["dispatch"]["operation_id"], json!(dispatch));
    assert_eq!(receipt["dispatch"]["resumed"], true);
    assert_eq!(receipt["observation"]["state"], "published");
    assert_eq!(receipt["hold_cleared"], true);
    c.resumed_once(dispatch);
    assert_eq!(
        c.decision().await,
        None,
        "delivery announces the result again"
    );
    assert_eq!(
        c.recover(operation, latest).await.unwrap(),
        receipt,
        "a replay"
    );
    c.resumed_once(dispatch);

    let step = c.duplicate().await;
    retainable(&step);
    assert_eq!(step.outcome, "published");
    c.resumed_once(dispatch);
    c.delivers_one_pull_request().await;
    assert!(c.env.holds_task().await);
}

/// The operator's own replay of the original request already published the
/// commit while the result stayed held (Worker #186 had to be opened by hand).
#[tokio::test]
async fn an_applied_receipt_found_after_the_hold_is_consumed_without_any_push() {
    let c = Box::pin(Case::new()).await;
    c.refusal_limit(1).await;
    let dispatch = c.intent(5).await;
    c.journal.unavailable.store(true, Ordering::SeqCst);
    let (_, latest) = c.duplicate_with_id().await;
    assert!(c.decision().await.is_some());
    // aq-git recorded the replay as applied; GitHub holds the same commit.
    c.journal.set(dispatch, "applied");
    c.journal.unavailable.store(false, Ordering::SeqCst);

    let receipt = c.recover(Uuid::new_v4(), latest).await.unwrap();
    assert_eq!(receipt["dispatch"]["resumed"], false);
    assert_eq!(receipt["dispatch"]["journal"]["published"], true);
    assert_eq!(receipt["observation"]["state"], "published");
    assert_eq!(receipt["hold_cleared"], true);
    assert_eq!(c.decision().await, None);
    // Reconciling the original journal itself, as the operator did, proves it too.
    let original = c.recover(Uuid::new_v4(), dispatch).await.unwrap();
    assert_eq!(original["observation"]["state"], "published");
    assert_eq!(original["hold_cleared"], false, "already lifted");

    assert_eq!(c.duplicate().await.outcome, "published");
    assert!(c.pushes().is_empty(), "the host never pushed");
    c.delivers_one_pull_request().await;
}

#[tokio::test]
async fn concurrent_reconciliations_resume_the_intent_once() {
    let c = Box::pin(Case::new()).await;
    let dispatch = c.intent(3).await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let (first, second) = tokio::join!(c.recover(a, dispatch), c.recover(b, dispatch));
    let (first, second) = (first.unwrap(), second.unwrap());
    for receipt in [&first, &second] {
        assert_eq!(receipt["observation"]["state"], "published");
    }
    // One of them resumed the intent; the other found its receipt.
    let resumed = [&first, &second]
        .iter()
        .filter(|r| r["dispatch"]["resumed"] == true)
        .count();
    assert_eq!(resumed, 1, "{first}\n{second}");
    c.resumed_once(dispatch);
    assert_eq!(c.recover(a, dispatch).await.unwrap(), first);
    assert_eq!(c.recover(b, dispatch).await.unwrap(), second);
    assert_eq!(c.duplicate().await.outcome, "published");
    c.resumed_once(dispatch);
}

/// The LFS publication scenario (L11): a refused upload was never sent again,
/// because aq-git does not journal why it failed.
#[tokio::test]
async fn a_failed_lfs_upload_names_its_cause_and_the_same_operation_is_sent_until_it_lands() {
    let c = Box::pin(Case::new()).await;
    c.journal.absent_by_default.store(true, Ordering::SeqCst);
    let operation = c.dispatch().await;
    c.journal.set(operation, "intent");
    *c.journal.upload_failures.lock().unwrap() =
        vec!["lfs_object_unavailable", "lfs_remote_denied"];
    let mut request = c.request();
    request["lfs_publication_wait"] = json!({"cause":"lfs_remote_denied"});
    for code in ["lfs_remote_denied", "lfs_object_unavailable"] {
        let step = c.step(operation, &request).await;
        assert_eq!(step.outcome, "refused");
        assert_eq!(step.lfs_failure, Some(code));
        assert!(c.pushes().is_empty());
    }
    // Another publication of the result that may still land forbids sending it.
    let peer = c.original().await;
    c.journal.set(peer, "dispatched");
    c.step(operation, &request).await;
    assert!(c.pushes().is_empty());
    c.journal.set(peer, "absent");
    assert_eq!(c.step(operation, &request).await.outcome, "published");
    c.resumed_once(operation);
}

#[tokio::test]
async fn a_dispatched_journal_is_never_sent_again() {
    let c = Box::pin(Case::new()).await;
    c.refusal_limit(100).await;
    c.journal.absent_by_default.store(true, Ordering::SeqCst);
    let dispatch = c.dispatch().await;
    c.journal.set(dispatch, "dispatched");
    // The forge does not hold the commit, so operation.reconcile stays uncertain.
    *c.journal.head.lock().unwrap() = None;
    let (step, latest) = c.duplicate_with_id().await;
    retainable(&step);
    assert_eq!(step.diagnostic, Some("reconciliation_required"));
    let receipt = c.recover(Uuid::new_v4(), latest).await.unwrap();
    assert!(receipt["dispatch"].is_null(), "{receipt}");
    assert_eq!(receipt["observation"]["state"], "held");
    assert!(c.pushes().is_empty());
    assert_eq!(c.redispatches().await, 0);
}

#[tokio::test]
async fn a_dispatched_peer_of_the_same_result_forbids_resuming_an_intent() {
    let c = Box::pin(Case::new()).await;
    c.refusal_limit(100).await;
    let dispatch = c.intent(1).await;
    let peer = c.original().await;
    c.journal.set(peer, "dispatched");
    let step = c.duplicate().await;
    assert_eq!(step.diagnostic, Some("reconciliation_required"));
    assert!(c.pushes().is_empty());
    assert_eq!(c.recoveries().await[0]["dispatch"], Value::Null);
    assert_eq!(c.journal.journals.lock().unwrap()[&dispatch], "intent");
}

#[tokio::test]
async fn an_intent_resumes_only_for_its_exact_request_and_a_bounded_unique_history() {
    let c = Box::pin(Case::new()).await;
    c.refusal_limit(100).await;
    let dispatch = c.intent(1).await;
    for (field, value) in [
        ("operation_id", json!(Uuid::new_v4())),
        ("repository_id", json!(Uuid::new_v4())),
        ("binding_generation", json!(c.id.binding_generation + 1)),
        ("source_ref", json!("refs/heads/aq/other")),
        ("expected_source", json!("b".repeat(40))),
        ("expected_old", json!("b".repeat(40))),
    ] {
        *c.journal.forged.lock().unwrap() = Some((field, value));
        let step = c.duplicate().await;
        assert_eq!(step.diagnostic, Some("reconciliation_required"), "{field}");
        assert!(c.pushes().is_empty(), "{field}");
    }
    *c.journal.forged.lock().unwrap() = None;
    // Another result revision is not this result.
    let mut other = c.id.clone();
    other.revision = "f".repeat(64);
    assert!(
        publication::reconcile(
            &c.pool,
            &c.delivery,
            &c.target,
            &other,
            Uuid::new_v4(),
            dispatch,
            c.env.f.actor
        )
        .await
        .is_err()
    );
    // A second pending intent of the same result: not exactly one.
    let second = c.original().await;
    c.journal.set(second, "intent");
    assert_eq!(
        c.duplicate().await.diagnostic,
        Some("reconciliation_required")
    );
    assert!(c.pushes().is_empty());
    c.journal.set(second, "absent");
    // More prior publications than the bound: fail closed.
    for _ in 0..25 {
        c.original().await;
    }
    assert_eq!(
        c.duplicate().await.diagnostic,
        Some("reconciliation_required")
    );
    assert!(c.pushes().is_empty());
    assert!(c.env.holds_task().await);
}

#[tokio::test]
async fn exact_forge_head_supersedes_a_resumable_intent_without_another_push() {
    let c = Box::pin(Case::new()).await;
    let dispatch = c.intent(1).await;
    *c.forge.branch.lock().unwrap() = Some(Some(c.id.head.clone()));
    let receipt = c.recover(Uuid::new_v4(), dispatch).await.unwrap();
    assert_eq!(receipt["observation"]["receipt"], "forge_branch");
    assert_eq!(receipt["observation"]["head"], c.id.head);
    assert!(c.pushes().is_empty());
    assert!(c.env.holds_task().await);
}

#[tokio::test]
async fn reconcile_merge_operation_returns_typed_reason_and_actual_kind() {
    let c = Box::pin(Case::new()).await;
    let operation = c.original().await;
    sqlx::query("UPDATE playbook_host_operations SET command_name='pull_request.merge' WHERE operation_id=$1")
        .bind(operation).execute(&c.pool).await.unwrap();
    let error = c.recover(Uuid::new_v4(), operation).await.unwrap_err();
    assert!(
        matches!(&error, aq_delivery::DeliveryError::NotAPublicationOperation { operation_kind }
        if operation_kind == "pull_request.merge")
    );
    assert!(error.to_string().contains("not_a_publication_operation"));
    assert_eq!(c.journal.reads.load(Ordering::SeqCst), 0);
    assert!(c.pushes().is_empty());
    assert!(c.recoveries().await.is_empty());
    assert!(c.env.holds_task().await);
}
