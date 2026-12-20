use super::*;
use aq_admission::transport::ProcessOutcome;
use aq_delivery::{commands, external_merge as merge, retained_publication as publication};
use axum::http::StatusCode;

struct Squash {
    held: Held,
    id: publication::Identity,
    target: commands::DeliveryTarget,
    merged: merge::Merged,
    main: String,
    tree: String,
}

impl Squash {
    async fn new(different_tree: bool, outcome: ProcessOutcome, human: bool) -> Self {
        let repo = Repo::new();
        let base = repo.write("f", "original\n").commit();
        let head = repo.write("f", "delivered\n").commit();
        let tree = repo.oid("HEAD^{tree}");
        repo.git(&["reset", "--hard", &base]);
        repo.write("f", "delivered\n");
        if different_tree {
            repo.write("extra", "different tree\n");
        }
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-qm", "Squash the PR"]);
        let merged = repo.oid("HEAD");
        assert_ne!(merged, head);
        assert_eq!(repo.oid(&format!("{head}^")), repo.oid("HEAD^"));
        assert_eq!(repo.oid("HEAD^{tree}") != tree, different_tree);
        let main = repo.write("later", "unrelated\n").commit();

        let mut worker = fixture().await;
        worker.profiled.source.base.hex.clone_from(&base);
        let (f, _, mut report) = Box::pin(prepare_on_checks(
            worker,
            true,
            true,
            None,
            false,
            Some(default_policy("required")),
            false,
            Some((vec![], human)),
        ))
        .await;
        report.outcome = outcome;
        let env = Box::pin(finish_auto_env(
            f,
            report,
            StatusCode::OK,
            ReportSource::PushedAt(head.clone()),
        ))
        .await;
        let held = Box::pin(synced(env, head)).await;
        *held.git.repo.lock().unwrap() = Some(repo);
        let source = admitted(&held.env).await;
        let pool = held.env.f.db.pool().await;
        let report = held.env.report.report_id;
        let revision: String = sqlx::query_scalar(
            "SELECT report_digest FROM profiled_result_reports WHERE report_id=$1",
        )
        .bind(report)
        .fetch_one(&pool)
        .await
        .unwrap();
        let id = publication::identity(
            &mut pool.acquire().await.unwrap(),
            source.project_id,
            report,
            &revision,
            source.repository_id,
        )
        .await
        .unwrap();
        let git = commands::GitTarget {
            repository_id: id.repository_id,
            binding_generation: id.binding_generation,
        };
        let onboarding = json!({"binding_generation":id.binding_generation,
            "request":{"github":{"owner":"aq","name":"fixture"}},"default_branch":"main"});
        sqlx::query("INSERT INTO repository_onboardings(operation_id,actor_id,request_digest,project_id,repository_id,step,state,created_at_ms,updated_at_ms) VALUES($1,$2,repeat('b',64),$3,$4,'bound',$5,$6,$6)")
            .bind(Uuid::new_v4()).bind(held.env.f.actor).bind(id.project_id).bind(id.repository_id)
            .bind(onboarding).bind(NOW as i64).execute(&pool).await.unwrap();
        let target = commands::onboarded_target(&pool, id.project_id, git)
            .await
            .unwrap()
            .unwrap();
        let merged = merge::Merged {
            pull_request: 170,
            url: "https://github.com/aq/fixture/pull/170".into(),
            pull_request_head: id.head.clone(),
            merge_sha: merged,
            base_branch: "main".into(),
            required_checks: vec!["browser".into(), "typecheck/build".into()],
            fit: merge::Fit::Exact,
            patches: None,
        };
        let case = Self {
            held,
            id,
            target,
            merged,
            main,
            tree,
        };
        case.sync(&case.main, NOW + 1).await;
        case
    }

    async fn sync(&self, head: &str, at: u64) {
        let sync = MainSync {
            schema_version: 1,
            project_id: self.id.project_id,
            repository_id: self.id.repository_id,
            binding_generation: self.id.binding_generation,
            reference: "refs/heads/main".into(),
            head: head.into(),
            retention_handle: Uuid::new_v4(),
            synced_at_ms: at,
        };
        main_sync::record(&self.held.env.f.db.pool().await, &sync, at)
            .await
            .unwrap();
    }

    async fn record(&self, id: &publication::Identity) -> Uuid {
        let op = Uuid::new_v4();
        let pool = self.held.env.f.db.pool().await;
        let mut tx = pool.begin().await.unwrap();
        merge::record(
            &mut tx,
            (&self.target, id),
            (op, self.held.env.f.actor),
            &self.merged,
            NOW as i64,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        op
    }

    fn receipt(&self, operation: Uuid, exit: i32) -> Value {
        let mut receipt = self.held.receipt(operation, exit);
        receipt["published_head"] = json!(self.main);
        receipt["commands"] = json!([
            {"command":"dashboard browser tests","exit_code":exit},
            {"command":"dashboard typecheck and build","exit_code":0}
        ]);
        receipt
    }
}

#[tokio::test]
async fn same_parent_squash_survives_later_main_and_settles_once() {
    let case = Box::pin(Squash::new(false, ProcessOutcome::Success, false)).await;
    let held = &case.held;
    let operation = Uuid::new_v4();
    let receipt = case.receipt(operation, 0);
    held.refused(receipt.clone(), observed::NOT_IN_MAIN).await;
    let merge = case.record(&case.id).await;
    let off_main = {
        let repo = held.git.repo.lock().unwrap();
        let repo = repo.as_ref().unwrap();
        repo.git(&["checkout", "--detach", &held.base]);
        repo.write("other", "other main\n").commit()
    };
    case.sync(&off_main, NOW + 2).await;
    let mut off_main_receipt = receipt.clone();
    off_main_receipt["published_head"] = json!(off_main);
    held.refused(off_main_receipt, merge::NOT_IN_SYNCED_MAIN)
        .await;
    case.sync(&case.main, NOW + 3).await;
    held.refused(case.receipt(operation, 1), observed::CI_FAILED)
        .await;
    let mut stale = receipt.clone();
    stale["published_head"] = json!(case.merged.merge_sha);
    held.refused(stale, "latest synced main").await;

    let graph = &held.env.recovery;
    graph.write_status.store(503, Ordering::SeqCst);
    let (status, first) = held.observe(receipt.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["delivery"]["kind"], "aq.delivered-by-squash.v1");
    assert_eq!(first["delivery"]["original_head"], case.id.head);
    assert_eq!(first["delivery"]["published_head"], case.main);
    assert_eq!(
        first["delivery"]["integration"]["merge_operation_id"],
        json!(merge)
    );
    assert_eq!(
        first["delivery"]["integration"]["merge_sha"],
        case.merged.merge_sha
    );
    assert_eq!(first["delivery"]["integration"]["parent"], held.base);
    assert_eq!(first["delivery"]["integration"]["tree"], case.tree);
    assert_eq!(first["settlement"]["settled"], "pending", "{first}");
    assert!(held.env.holds_task().await);
    assert_eq!(held.decision().await, None);
    assert_eq!(held.receipts().await, 1);
    let reads = held.git.operations();

    let pool = held.env.f.db.pool().await;
    let next: i64 = sqlx::query_scalar(
        "SELECT next_graph_check_at_ms FROM profiled_auto_settlements WHERE report_id=$1",
    )
    .bind(case.id.report_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    held.env.f.time.store(next, Ordering::SeqCst);
    graph.write_status.store(200, Ordering::SeqCst);
    let (status, complete) = held.observe(receipt.clone()).await;
    assert_eq!(status, StatusCode::OK, "{complete}");
    assert_eq!(complete["delivery"], first["delivery"]);
    assert_eq!(complete["settlement"]["settled"], "completed");
    assert_eq!(held.decision().await.as_deref(), Some("completed"));
    assert!(!held.env.holds_task().await);
    assert_eq!(held.observe(receipt).await, (StatusCode::OK, complete));
    assert_eq!(held.git.operations(), reads, "replay uses the frozen proof");
    assert_eq!(held.receipts().await, 1);
    assert_eq!(settlement_rows(&held.env.f, case.id.report_id).await, 1);
    {
        let writes = held.env.bodies.lock().unwrap();
        assert_eq!(writes.len(), 2);
        assert_eq!(
            writes[0], writes[1],
            "retry uses the original Graph payload"
        );
    }

    let required = main_sync::OfferAncestry::of_completed(
        &pool,
        case.target.git.clone(),
        Uuid::new_v4(),
        vec![case.id.task_id],
    )
    .await
    .unwrap();
    let socket = held._dir.path().join("git.sock");
    let follower = main_sync::MainFollower::new(&pool, &socket, || NOW + 1);
    let base = required
        .verify_or_refresh(&follower, &case.main, None)
        .await
        .unwrap();
    assert!(base.is_none(), "dependent can use the current synced main");
}

#[tokio::test]
async fn squash_with_wrong_identity_different_tree_or_reverted_change_stays_held() {
    for (wrong_revision, different_tree, revert, reason) in [
        (true, false, false, observed::NOT_IN_MAIN),
        (false, true, false, "squash_tree_differs"),
        (false, false, true, observed::REVERTED),
    ] {
        let mut case = Box::pin(Squash::new(different_tree, ProcessOutcome::Success, false)).await;
        let mut id = case.id.clone();
        if wrong_revision {
            id.revision = "b".repeat(64);
        }
        case.record(&id).await;
        if revert {
            let head = {
                let repo = case.held.git.repo.lock().unwrap();
                repo.as_ref().unwrap().write("f", "original\n").commit()
            };
            case.sync(&head, NOW + 2).await;
            case.main = head;
        }
        case.held
            .refused(case.receipt(Uuid::new_v4(), 0), reason)
            .await;
    }
}

#[tokio::test]
async fn squash_cannot_complete_a_failed_result_or_pass_an_owner_gate() {
    for (outcome, human, reason) in [
        (
            ProcessOutcome::Failed,
            false,
            "delivery_result_not_deliverable",
        ),
        (ProcessOutcome::Success, true, "owner_review_required"),
    ] {
        let case = Box::pin(Squash::new(false, outcome, human)).await;
        case.record(&case.id).await;
        case.held
            .refused(case.receipt(Uuid::new_v4(), 0), reason)
            .await;
    }
}
