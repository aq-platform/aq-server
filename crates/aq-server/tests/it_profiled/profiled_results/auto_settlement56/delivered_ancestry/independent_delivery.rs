//! Task 98fd1031, the Dashboard #174 shape: a Git-granted attempt stopped
//! with a failed result and still holds its task. The work was recovered and
//! merged through another change, and protected main passed CI. A supervised
//! decision on that independent evidence completes the task once, records the
//! attempt's disposition with the completion and keeps the failed report.
//! Git patches are real `git diff` output; Graph and aq-git are scripted peers.
use super::*;
use aq_playbook_domain::delivery_decisions::{Settled, undeliverable_completions};
use axum::http::StatusCode;

/// The recovered change (Dashboard #174's merge), already in [`MAIN`].
const DELIVERED: &str = "174a174a174a174a174a174a174a174a174a174a";

struct Case {
    held: Held,
    pool: sqlx::PgPool,
    forge: followthrough::Forge,
    machine: axum::Router,
    token: String,
    subject: Value,
    task: Uuid,
}

impl Case {
    async fn new() -> Self {
        Box::pin(Self::with(transport::ProcessOutcome::Failed)).await
    }

    async fn with(outcome: transport::ProcessOutcome) -> Self {
        Box::pin(Self::with_report(outcome, false)).await
    }

    async fn with_report(outcome: transport::ProcessOutcome, no_change: bool) -> Self {
        let conclusion =
            no_change.then_some("Changes: none; Checks: verification passed; Limits: none");
        Box::pin(Self::concluding(outcome, conclusion)).await
    }

    async fn concluding(outcome: transport::ProcessOutcome, unchanged: Option<&str>) -> Self {
        let mut held = Box::pin(granted_report_concluding(
            fixture().await,
            outcome,
            Some(read_only_profile()),
            unchanged,
        ))
        .await;
        let pool = held.env.f.db.pool().await;
        let repo = Repo::new();
        let base = repo.write("dashboard.sql", "SELECT false;\n").commit();
        let delivered = repo.write("dashboard.sql", "SELECT true;\n").commit();
        let main = repo.write("README", "later unrelated edit\n").commit();
        let (change, later) = repo.history(&base, &delivered, &main);
        {
            let mut patches = held.git.patches.lock().unwrap();
            patches.insert((held.base.clone(), DELIVERED.into()), change);
            patches.insert((DELIVERED.into(), MAIN.into()), later);
        }
        let report = held.env.report.report_id;
        let revision: String = sqlx::query_scalar(
            "SELECT report_digest FROM profiled_result_reports WHERE report_id=$1",
        )
        .bind(report)
        .fetch_one(&pool)
        .await
        .unwrap();
        let forge = followthrough::forge(&mut held, &pool).await;
        *forge.head.lock().unwrap() = MAIN.into();
        *forge.status_head.lock().unwrap() = MAIN.into();
        let project = held.env.f.selection.lineage.project_id;
        let state = &held.env.f.state;
        let token = common::supervisor::supervisor_token(state, &pool, Some(project)).await;
        let owner = aq_server::build_admin_router(state.clone());
        let machine = aq_server::build_worker_router_with_owner_app(state.clone(), owner);
        let subject = json!({"project_id":project,"report_id":report,"revision":revision});
        let task = held.env.f.selection.lineage.task_id;
        Self {
            held,
            pool,
            forge,
            machine,
            token,
            subject,
            task,
        }
    }

    async fn call(&self, input: Option<Value>) -> (StatusCode, Value) {
        let mut params = self.subject.clone();
        let command = if let Some(input) = input {
            params
                .as_object_mut()
                .unwrap()
                .extend(input.as_object().unwrap().clone());
            "result.delivery.independent.accept"
        } else {
            "result.delivery.independent.show"
        };
        common::supervisor::supervised(&self.machine, &self.token, command, params).await
    }

    async fn show(&self) -> Value {
        let (status, shown) = self.call(None).await;
        assert_eq!(status, StatusCode::OK, "{shown}");
        shown
    }

    fn decision(&self, basis: &Value) -> Value {
        let acceptance: serde_json::Map<_, _> = basis["acceptance_criteria"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["id"].as_str().unwrap().to_owned(),
                    json!("Dashboard #174 merged the recovered change; the first-attempt regression passes on protected main."),
                )
            })
            .collect();
        json!({"operation_id":Uuid::new_v4(),"repository_id":basis["repository_id"],
            "attempt_id":basis["attempt_id"],"assignment_generation":basis["assignment_generation"],
            "task_version":basis["task_version"],"published_head":MAIN,
            "delivered_base":self.held.base,"delivered_head":DELIVERED,
            "commands":[{"command":"npm test -- first-attempt regression","exit_code":0},
                {"command":"playwright shard 1/2 and 2/2","exit_code":0}],
            "acceptance":acceptance,
            "reason":"The failed attempt cannot certify success; independent CI on protected main covers every criterion."})
    }

    async fn original(&self) -> (Vec<u8>, Value) {
        sqlx::query_as(
            "SELECT r.report_bytes,COALESCE(to_jsonb(p),'null'::jsonb) FROM profiled_result_reports r
             LEFT JOIN delivery_pushed_results p USING(report_id) WHERE r.report_id=$1",
        )
        .bind(self.held.env.report.report_id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn decisions(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM independent_delivery_decisions")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn main(&self) -> MainSync {
        let admitted = admitted(&self.held.env).await;
        let scope = main_sync::Scope::new(
            admitted.project_id,
            admitted.repository_id,
            admitted.repository_binding_generation,
            "refs/heads/main",
        );
        main_sync::latest(&self.pool, &scope)
            .await
            .unwrap()
            .unwrap()
    }

    async fn accept_with_change(
        &self,
        decision: Value,
        pause_read: &Mutex<Option<Arc<GitPause>>>,
        change: impl Future<Output = ()>,
    ) -> (StatusCode, Value) {
        let pause = Arc::new(GitPause::default());
        *pause_read.lock().unwrap() = Some(pause.clone());
        let acceptance = self.call(Some(decision));
        tokio::pin!(acceptance);
        tokio::select! {
            () = pause.entered.notified() => {}
            early = &mut acceptance => panic!("acceptance finished before the read: {early:?}"),
        }
        change.await;
        pause.resume.notify_one();
        acceptance.await
    }

    async fn refuses_with_change(
        &self,
        decision: Value,
        pause_read: &Mutex<Option<Arc<GitPause>>>,
        change: impl Future<Output = ()>,
        reason: &str,
    ) {
        let (status, out) = self.accept_with_change(decision, pause_read, change).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reason}: {out}");
        assert!(out.to_string().contains(reason), "{reason}: {out}");
        assert_eq!(self.decisions().await, 0);
        let env = &self.held.env;
        assert_eq!(settlement_rows(&env.f, env.report.report_id).await, 0);
        assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    }

    async fn hold(&self) {
        let env = &self.held.env;
        sqlx::query("INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at) VALUES($1,$2,1,$3,'lineage_retry_budget_exhausted',$4,'held for the owner',to_timestamp($5))")
            .bind(Uuid::new_v4()).bind(self.task).bind(env.f.selection.lineage.project_id)
            .bind(env.report.binding.attempt_id).bind(NOW as f64 / 1000.0)
            .execute(&self.pool).await.unwrap();
    }

    async fn clear_hold(&self) {
        sqlx::query(
            "UPDATE task_holds SET cleared_at=now(),cleared_by='task_closed' WHERE task_id=$1",
        )
        .bind(self.task)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn advance_to_next_check(&self) {
        let env = &self.held.env;
        let next: i64 = sqlx::query_scalar(
            "SELECT next_graph_check_at_ms FROM profiled_auto_settlements WHERE report_id=$1",
        )
        .bind(env.report.report_id)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        env.f.time.store(next, Ordering::SeqCst);
    }

    /// Refused with `reason`, and nothing recorded, sent or released.
    async fn refuses(&self, decision: Value, reason: &str) {
        let (status, out) = self.call(Some(decision)).await;
        assert!(
            matches!(
                status,
                StatusCode::CONFLICT | StatusCode::BAD_REQUEST | StatusCode::SERVICE_UNAVAILABLE
            ),
            "{reason}: {status} {out}"
        );
        assert!(out.to_string().contains(reason), "{reason}: {out}");
        assert_eq!(self.decisions().await, 0);
        assert_eq!(self.held.env.writes.load(Ordering::SeqCst), 0);
        assert!(self.held.env.holds_task().await);
    }
}

#[tokio::test]
async fn independent_accept_uses_complete_path_evidence_without_binary_patches() {
    use path_proof::{Evidence, LaterPath};

    let c = Box::pin(Case::new()).await;
    let held = &c.held;
    let env = &held.env;
    super::super::replacement::seed_agent_binding(env, &read_only_profile()).await;
    env.recovery.cas.store(true, Ordering::SeqCst);
    let shown = c.show().await;
    let decision = c.decision(&shown["basis"]);

    // Both patch reads refuse. The original deadline is the typed aq-git
    // response, not a transport timeout. No patch can rescue a bad path proof.
    let original = (held.base.clone(), DELIVERED.into());
    for (later, evidence, code) in [
        (LaterPath::Edited, Evidence::Complete, "deadline_exceeded"),
        (LaterPath::Intact, Evidence::Missing, "limit_exceeded"),
        (LaterPath::Intact, Evidence::Truncated, "deadline_exceeded"),
        (LaterPath::Intact, Evidence::TruncatedDiff, "limit_exceeded"),
    ] {
        path_proof::history_at(held, DELIVERED, later, evidence);
        {
            let mut refusals = held.git.patch_refusals.lock().unwrap();
            refusals.insert(original.clone(), code);
            refusals.insert((DELIVERED.into(), MAIN.into()), "limit_exceeded");
        }
        c.refuses(decision.clone(), observed::UNVERIFIABLE).await;
    }

    path_proof::history_at(held, DELIVERED, LaterPath::Intact, Evidence::Complete);
    let offset = held.git.requests.lock().unwrap().len();
    let (status, accepted) = c.call(Some(decision.clone())).await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    let change = &accepted["receipt"]["provenance"]["change"];
    assert!(change.get("original_sha256").is_none(), "{change}");
    assert!(change.get("later_sha256").is_none(), "{change}");
    let proof = &change["later_path_proof"];
    assert_eq!(proof["kind"], "original_paths_v1");
    assert_eq!(proof["base"], json!(held.base));
    assert_eq!(proof["original_head"], DELIVERED);
    assert_eq!(proof["published_head"], MAIN);
    let entries = proof["entries"].as_object().unwrap();
    assert_eq!(entries.len(), 9, "{proof}");
    assert_eq!(entries[&hex::encode("exec")]["mode"], "100755");
    assert_eq!(entries[&hex::encode("link")]["mode"], "120000");
    assert!(entries[&hex::encode("deleted")].is_null());

    {
        let requests = held.git.requests.lock().unwrap();
        let requests = &requests[offset..];
        assert!(requests.iter().any(|r| r["operation"] == "diff"));
        assert!(
            requests
                .iter()
                .any(|r| { r["operation"] == "tree" && r["params"]["entry"]["encoding"] == "hex" })
        );
        assert!(
            requests.iter().all(|r| r["operation"] != "diff.patch"),
            "{requests:?}"
        );
    }
    assert_eq!(accepted["settlement"]["disposition"], "confirmed");
    let (status, replayed) = c.call(Some(decision)).await;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    assert_eq!(replayed, accepted);
    assert_eq!(c.decisions().await, 1);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert!(!env.holds_task().await);
}

#[tokio::test]
async fn same_head_sync_refresh_during_independent_accept_settles_once() {
    let c = Box::pin(Case::new()).await;
    let env = &c.held.env;
    super::super::replacement::seed_agent_binding(env, &read_only_profile()).await;
    env.recovery.cas.store(true, Ordering::SeqCst);
    let shown = c.show().await;
    assert_eq!(shown["basis"]["effects_quiescent"], true);
    let decision = c.decision(&shown["basis"]);
    let main = c.main().await;
    let refreshed = MainSync {
        synced_at_ms: main.synced_at_ms + 1,
        ..main.clone()
    };

    let (status, accepted) = c
        .accept_with_change(decision.clone(), &c.held.git.pause_contains, async {
            main_sync::record(&c.pool, &refreshed, refreshed.synced_at_ms)
                .await
                .unwrap();
            // Only the timestamp in the latest receipt has changed.
            assert_eq!(c.main().await, refreshed);
            assert_ne!(main.synced_at_ms, refreshed.synced_at_ms);
            assert_eq!(c.show().await, shown);
        })
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "same-head refresh of synced_at_ms from {} to {}: {accepted}",
        main.synced_at_ms,
        refreshed.synced_at_ms
    );
    let receipt = &accepted["receipt"];
    assert_eq!(c.forge.check_reads.load(Ordering::SeqCst), 1);
    assert_eq!(receipt["operation_id"], decision["operation_id"]);
    assert_eq!(accepted["settlement"]["dispatch_count"], 1);
    assert_eq!(
        accepted["settlement"]["evidence"]["independent_delivery"],
        decision["operation_id"]
    );
    assert_eq!(receipt["provenance"]["published_head"], main.head);
    assert_eq!(
        receipt["provenance"]["main_retention_handle"],
        json!(main.retention_handle)
    );
    assert_eq!(
        receipt["provenance"]["required_ci"],
        json!({"kind":"github_required_checks","checks":["tests"]})
    );
    let recorded = c.show().await;
    assert_eq!(recorded["receipt"], *receipt);
    assert_eq!(recorded["settlement"]["disposition"], "confirmed");
    assert!(recorded["settlement"]["graph_receipt"].is_object());
    assert!(!env.holds_task().await);

    // A later observation of the same retained commit cannot reopen settlement.
    let latest = MainSync {
        synced_at_ms: refreshed.synced_at_ms + 1,
        ..refreshed
    };
    main_sync::record(&c.pool, &latest, latest.synced_at_ms)
        .await
        .unwrap();
    let reads = c.held.git.operations();
    let (status, replayed) = c.call(Some(decision.clone())).await;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    assert_eq!(replayed, accepted);
    assert_eq!(c.held.git.operations(), reads);
    assert_eq!(c.forge.check_reads.load(Ordering::SeqCst), 1);
    assert_eq!(c.decisions().await, 1);
    assert_eq!(settlement_rows(&env.f, env.report.report_id).await, 1);
    let bodies = env.bodies.lock().unwrap();
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(bodies.len(), 1);
    assert_eq!(
        bodies[0]["operations"],
        json!([{"op":"update_node","id":c.task,"expected_version":decision["task_version"],
            "patch":{"task_state":"completed"}}])
    );
}

#[tokio::test]
async fn independent_accept_rechecks_main_binding_target_and_claim_after_ci() {
    let c = Box::pin(Case::new()).await;
    let env = &c.held.env;
    super::super::replacement::seed_agent_binding(env, &read_only_profile()).await;
    let decision = c.decision(&c.show().await["basis"]);
    let mut main = c.main().await;
    let changed_basis = "the delivery target, project binding or synced main changed";
    // Change authority after the command has resolved the target for exact CI.
    let pause_ci = &c.forge.pause_status;
    c.refuses_with_change(
        decision.clone(),
        pause_ci,
        c.hold(),
        "the task has an owner hold",
    )
    .await;
    assert!(env.holds_task().await);
    c.clear_hold().await;

    // A different head requires a new handle. A new handle alone also fences acceptance.
    for head in ["6".repeat(40), main.head.clone()] {
        let moved = MainSync {
            head,
            retention_handle: Uuid::new_v4(),
            synced_at_ms: main.synced_at_ms + 1,
            ..main.clone()
        };
        c.refuses_with_change(
            decision.clone(),
            pause_ci,
            async {
                main_sync::record(&c.pool, &moved, moved.synced_at_ms)
                    .await
                    .unwrap();
            },
            changed_basis,
        )
        .await;
        assert!(env.holds_task().await);
        main.synced_at_ms = moved.synced_at_ms + 1;
        main_sync::record(&c.pool, &main, main.synced_at_ms)
            .await
            .unwrap();
    }

    c.refuses_with_change(
        decision.clone(),
        pause_ci,
        async {
            sqlx::query(
                "UPDATE project_execution_bindings SET revision=revision+1 WHERE project_id=$1",
            )
            .bind(main.project_id)
            .execute(&c.pool)
            .await
            .unwrap();
        },
        changed_basis,
    )
    .await;

    let other = MainSync {
        reference: "refs/heads/other".into(),
        ..main.clone()
    };
    main_sync::record(&c.pool, &other, other.synced_at_ms)
        .await
        .unwrap();
    for (field, changed, original, reason) in [
        (
            vec!["publication", "target"],
            json!(other.reference),
            json!(main.reference),
            changed_basis,
        ),
        (
            vec!["repository_binding_generation"],
            json!(main.binding_generation + 1),
            json!(main.binding_generation),
            "repository binding changed",
        ),
    ] {
        let update = |value| {
            sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,$2,$3) WHERE project_id=$1")
                .bind(main.project_id)
                .bind(&field)
                .bind(value)
                .execute(&c.pool)
        };
        c.refuses_with_change(
            decision.clone(),
            pause_ci,
            async {
                update(changed).await.unwrap();
            },
            reason,
        )
        .await;
        assert!(env.holds_task().await);
        update(original).await.unwrap();
    }

    c.refuses_with_change(
        decision,
        pause_ci,
        async {
            let (status, receipt) = common::supervisor::supervised(
                &c.machine,
                &c.token,
                "attempt.abandon",
                json!({
                    "attempt_id": env.report.binding.attempt_id,
                    "operation_id": Uuid::new_v4(),
                    "reason": "Retire the stopped attempt during acceptance."
                }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{receipt}");
        },
        "the attempt no longer holds its task",
    )
    .await;
    assert!(!env.holds_task().await);
}

#[tokio::test]
async fn policy_held_merge_with_a_read_only_checkout_can_be_reviewed_once() {
    let c = Box::pin(Case::new()).await;
    let env = &c.held.env;
    let original = c.original().await;
    super::super::replacement::seed_agent_binding(env, &read_only_profile()).await;
    env.recovery.cas.store(true, Ordering::SeqCst);
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms)
        VALUES($1,$2,'held','policy',$3)",
    )
    .bind(env.report.report_id)
    .bind(c.task)
    .bind(NOW as i64)
    .execute(&c.pool)
    .await
    .unwrap();
    // The operator reconciled a protected merge of the retained work.
    // Ordinary replay leaves the policy hold intact. Independent review
    // must still prove the exact merge, CI and every criterion.
    let basis = c.show().await["basis"].clone();
    let mut wrong = c.decision(&basis);
    wrong["delivered_head"] = json!("6".repeat(40));
    sqlx::query(
        "INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,attempt_id,result_id,
         pull_request,target,target_ref,expected_head_sha,merge_sha,observed_at_ms)
         VALUES($1,$2,$3,$4,$5,236,$9,'refs/heads/main',$6,$7,$8)",
    )
    .bind(Uuid::new_v4())
    .bind(env.f.selection.lineage.project_id)
    .bind(c.task)
    .bind(env.report.binding.attempt_id)
    .bind(env.report.report_id)
    .bind(&c.held.head)
    .bind(DELIVERED)
    .bind(NOW as i64)
    .bind(json!({"git":{"repository_id":basis["repository_id"],"binding_generation":basis["binding_generation"]}}))
    .execute(&c.pool)
    .await
    .unwrap();
    c.refuses(wrong, "already has a verified delivery").await;
    // A read-only checkout has no separate delivery to approve. Its
    // request still has to match this attempt's approved grant.
    let sibling = Uuid::new_v4();
    let repository = Uuid::new_v4();
    let home = env.f.selection.lineage.project_id;
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
        VALUES($1,1,jsonb_build_object('enabled',true,'repository_id',$2::text,'repository_binding_generation',1),1,'{}')")
        .bind(sibling).bind(repository.to_string()).execute(&c.pool).await.unwrap();
    sqlx::query("INSERT INTO task_workspace_sources(home_project_id,task_id,target_project_id,project_revision,
        repository_id,binding_generation,commit_oid,access,state) VALUES($1,$2,$3,1,$4,1,$5,'read','approved')")
        .bind(home).bind(c.task).bind(sibling).bind(repository).bind(&c.held.base)
        .execute(&c.pool).await.unwrap();
    c.refuses(c.decision(&basis), "workspace delivery requires")
        .await;
    sqlx::query("INSERT INTO task_workspace_git_grants(attempt_id,home_project_id,task_id,target_project_id,project_revision,
        repository_id,binding_generation,commit_oid,access,task_ref,checkout_head)
        VALUES($1,$2,$3,$4,1,$5,1,$6,'read',$7,$6)")
        .bind(env.report.binding.attempt_id).bind(home).bind(c.task).bind(sibling).bind(repository)
        .bind(&c.held.base).bind(format!("refs/heads/aq/{}", c.task))
        .execute(&c.pool).await.unwrap();
    // Adding a worker after this checkout cannot change what was reviewed.
    sqlx::query(
        "UPDATE project_execution_bindings SET revision=2,
        binding=jsonb_set(binding,'{allowed_node_ids}',jsonb_build_array($2::uuid))
        WHERE project_id=$1",
    )
    .bind(sibling)
    .bind(Uuid::new_v4())
    .execute(&c.pool)
    .await
    .unwrap();
    // An approved input and the exact frozen grant must still agree.
    for (state, pin) in [("denied", &c.held.base), ("approved", &c.held.head)] {
        sqlx::query("UPDATE task_workspace_sources SET state=$2,commit_oid=$3 WHERE task_id=$1")
            .bind(c.task)
            .bind(state)
            .bind(pin)
            .execute(&c.pool)
            .await
            .unwrap();
        c.refuses(c.decision(&basis), "workspace delivery requires")
            .await;
    }
    sqlx::query("UPDATE task_workspace_sources SET commit_oid=$2 WHERE task_id=$1")
        .bind(c.task)
        .bind(&c.held.base)
        .execute(&c.pool)
        .await
        .unwrap();
    let decision = c.decision(&c.show().await["basis"]);
    // Reconciliation can refine a policy hold to a failed-process hold.
    // That still leaves the same protected merge for independent review.
    assert_eq!(
        settlement::complete_by_playbook(&env.f.state, env.report.report_id)
            .await
            .unwrap(),
        Settled::NotDeliverable
    );
    assert!(env.holds_task().await);
    assert_eq!(c.show().await["basis"], basis);
    // A follow-up preserved this query but rewrote the same line. An
    // automatic verdict or evidence for any other path is insufficient.
    let repo = Repo::new();
    let base = repo.write("dashboard.sql", "SELECT false;\n").commit();
    let delivered = repo.write("dashboard.sql", "SELECT true;\n").commit();
    let main = repo
        .write("dashboard.sql", "SELECT true AS ready;\n")
        .commit();
    let (_, later) = repo.history(&base, &delivered, &main);
    c.held
        .git
        .patches
        .lock()
        .unwrap()
        .insert((DELIVERED.into(), MAIN.into()), later);
    c.refuses(decision.clone(), "reviewed_paths").await;
    let mut decision = decision;
    decision["reviewed_paths"] = json!({"README":"Wrong path"});
    c.refuses(decision.clone(), "dashboard.sql").await;
    decision["reviewed_paths"] =
        json!({"dashboard.sql":"The query still returns true, now aliased as ready."});
    for _ in 0..2 {
        let (status, reply) = c.call(Some(decision.clone())).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let proof = &reply["receipt"]["provenance"]["change"];
        assert_eq!(proof["reviewed_paths"], decision["reviewed_paths"]);
        for key in ["original_sha256", "later_sha256"] {
            assert!(proof[key].as_str().is_some_and(|v| !v.is_empty()));
        }
        assert_eq!(reply["settlement"]["disposition"], "confirmed", "{reply}");
    }
    assert_eq!(c.decisions().await, 1);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert!(!env.holds_task().await);
    assert_eq!(c.original().await, original);
}

#[tokio::test]
async fn a_failed_holding_attempt_is_superseded_by_independent_delivery_once() {
    let c = Box::pin(Case::new()).await;
    let env = &c.held.env;
    let state = &env.f.state;
    let original = c.original().await;
    super::super::replacement::seed_agent_binding(env, &read_only_profile()).await;
    // The original attempt cannot certify success: its playbook holds it.
    assert_eq!(
        settlement::complete_by_playbook(state, env.report.report_id)
            .await
            .unwrap(),
        Settled::NotDeliverable
    );
    assert!(env.holds_task().await);

    let shown = c.show().await;
    let basis = &shown["basis"];
    assert_eq!(basis["original_outcome"], "failed", "{shown}");
    assert_eq!(basis["published_head"], MAIN);
    assert_eq!(basis["attempt_id"], json!(env.report.binding.attempt_id));
    assert_eq!(basis["effects_quiescent"], true);
    assert_eq!(c.decisions().await, 0, "show records nothing");
    let dependent_task = aq_admission::TaskRevision {
        workspace_id: env.f.selection.lineage.workspace_id,
        task_id: Uuid::new_v4(),
        version: 1,
        content_revision: 1,
    };
    let graph = state.agent_access.as_ref().unwrap();
    let blocked = graph.scheduling_readiness(&dependent_task).await.unwrap();
    assert_eq!(blocked.unsatisfied, [c.task]);

    // Graph is unavailable for the first send: the decision is durable, the
    // claim stays held and no replacement can start meanwhile.
    env.recovery.write_status.store(503, Ordering::SeqCst);
    let decision = c.decision(basis);
    let (a, b) = tokio::join!(
        c.call(Some(decision.clone())),
        c.call(Some(decision.clone()))
    );
    assert_eq!(a.0, StatusCode::OK, "{a:?}");
    assert_eq!(b.0, StatusCode::OK, "{b:?}");
    let receipt = a.1["receipt"].clone();
    assert_eq!(receipt, b.1["receipt"]);
    assert_eq!(
        receipt["attempt_disposition"],
        "superseded_by_independent_delivery"
    );
    assert_eq!(receipt["original"]["outcome"], "failed");
    assert_eq!(receipt["reviewer"]["kind"], "supervisor");
    assert_eq!(receipt["provenance"]["delivered_head"], DELIVERED);
    assert_eq!(
        receipt["provenance"]["required_ci"]["checks"],
        json!(["tests"])
    );
    assert_eq!(c.decisions().await, 1);
    assert_eq!(
        env.writes.load(Ordering::SeqCst),
        1,
        "one completion was sent"
    );
    assert_eq!(c.show().await["settlement"]["disposition"], "possible");
    assert!(
        env.holds_task().await,
        "the claim waits for the Graph receipt"
    );
    assert_eq!(
        replacement::assess_task(state, c.task, NOW).await.unwrap(),
        replacement::Assessment::Blocked("independent_delivery_pending")
    );
    let original_fact =
        |name: &str| serde_json::from_value(receipt["original"][name]["receipt"].clone()).unwrap();
    let selected_before_decision = replacement::Replacement {
        predecessor: env.report.binding.attempt_id,
        attempts_started: 1,
        exempt_attempts: 0,
        elapsed_ms: 0,
        stop_receipt: original_fact("stop"),
        retained_source_receipt: original_fact("retention"),
        effect_reconciliation_receipt: original_fact("effects"),
        needs_release: true,
    };
    let refused = replacement::release(state, c.task, &selected_before_decision)
        .await
        .unwrap_err();
    assert_eq!(
        refused.to_api_error().message,
        "independent_delivery_pending"
    );
    assert!(env.holds_task().await);
    // The playbook's own replay drives the same frozen intent, never a hold.
    assert_eq!(
        settlement::complete_by_playbook(state, env.report.report_id)
            .await
            .unwrap(),
        Settled::Pending
    );
    assert_eq!(
        settlement::return_by_playbook(state, env.report.report_id, "checks_failed")
            .await
            .unwrap(),
        Settled::Stale
    );

    // On restart, an intervening owner hold prevents a fresh Graph send.
    c.hold().await;
    c.advance_to_next_check().await;
    env.recovery.write_status.store(200, Ordering::SeqCst);
    let mut restarted = state.clone();
    restarted.store = aq_server::store::Store::connect_with(env.f.db.options())
        .await
        .unwrap();
    let error =
        aq_server::profiled_execution::expiry::check_graph_completion(&restarted, &mut None)
            .await
            .unwrap_err();
    assert!(
        error
            .to_api_error()
            .message
            .contains("an owner decision is pending")
    );
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert!(env.holds_task().await);

    // The durable completion remains runnable once the gate is cleared.
    c.clear_hold().await;
    c.advance_to_next_check().await;
    env.recovery.cas.store(true, Ordering::SeqCst);
    let mut after = None;
    aq_server::profiled_execution::expiry::check_graph_completion(&restarted, &mut after)
        .await
        .unwrap();
    assert_eq!(after, Some(env.report.report_id));
    assert!(
        !env.holds_task().await,
        "the Graph receipt released the claim"
    );
    let seen = c.show().await;
    assert_eq!(seen["receipt"], receipt);
    assert_eq!(seen["settlement"]["disposition"], "confirmed", "{seen}");
    assert!(seen["settlement"]["graph_receipt"].is_object());
    let ready = graph.scheduling_readiness(&dependent_task).await.unwrap();
    assert!(ready.ready);
    assert_eq!(ready.satisfied, 1);
    let decided: String =
        sqlx::query_scalar("SELECT decision FROM delivery_decisions WHERE result_id=$1")
            .bind(env.report.report_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(
        decided, "completed",
        "the delivery hold ended with the completion"
    );
    {
        let bodies = env.bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0], bodies[1], "the same payload was replayed");
    }

    // A replay answers the receipt without Git reads; another request is refused.
    let reads = c.held.git.operations();
    let (status, replayed) = c.call(Some(decision.clone())).await;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    assert_eq!(replayed["receipt"], receipt);
    assert_eq!(c.held.git.operations(), reads);
    let mut other = decision;
    other["operation_id"] = json!(Uuid::new_v4());
    let (status, out) = c.call(Some(other)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{out}");
    assert!(out.to_string().contains("a different decision"), "{out}");

    // The failed report and its pushed source are kept as they were, and the
    // completion is not reported as an undeliverable one.
    assert_eq!(c.original().await, original);
    let audit = undeliverable_completions(&mut c.pool.acquire().await.unwrap())
        .await
        .unwrap();
    assert!(
        audit
            .iter()
            .all(|row| row.report_id != env.report.report_id),
        "{audit:?}"
    );

    // A dependent task's base must contain the delivered change.
    let git = aq_delivery::commands::GitTarget {
        repository_id: serde_json::from_value(basis["repository_id"].clone()).unwrap(),
        binding_generation: basis["binding_generation"].as_u64().unwrap(),
    };
    let dependent =
        main_sync::OfferAncestry::of_completed(&c.pool, git, dependent_task.task_id, vec![c.task])
            .await
            .unwrap();
    assert!(dependent.pending_delivery().is_none());
    let follow = main_sync::MainFollower::new(
        &c.pool,
        &state.source_retention.as_ref().unwrap().config.git_socket,
        || NOW,
    );
    assert!(
        dependent
            .verify_or_refresh(&follow, MAIN, None)
            .await
            .is_ok()
    );
    c.held
        .git
        .ancestry
        .lock()
        .unwrap()
        .insert((DELIVERED.into(), c.held.base.clone()), false);
    assert!(
        dependent
            .verify_or_refresh(&follow, &c.held.base, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn independent_delivery_refuses_stale_unrelated_or_gated_evidence() {
    let c = Box::pin(Case::new()).await;
    let env = &c.held.env;
    let basis = c.show().await["basis"].clone();
    let decision = c.decision(&basis);
    *c.forge.head.lock().unwrap() = "6".repeat(40);
    c.refuses(decision.clone(), "the protected branch head changed")
        .await;
    *c.forge.head.lock().unwrap() = MAIN.into();
    // The forge reports CI for another commit despite the submitted head and commands.
    *c.forge.status_head.lock().unwrap() = "6".repeat(40);
    c.refuses(decision.clone(), "required CI evidence is unavailable")
        .await;
    *c.forge.status_head.lock().unwrap() = MAIN.into();
    assert_eq!(basis["effects_quiescent"], false);
    c.refuses(decision.clone(), "effects_unknown").await;
    for (key, value, reason) in [
        (
            "assignment_generation",
            json!(basis["assignment_generation"].as_u64().unwrap() + 1),
            "assignment_generation",
        ),
        (
            "attempt_id",
            json!(Uuid::new_v4()),
            "is not the report's attempt",
        ),
        ("repository_id", json!(Uuid::new_v4()), "repository_id"),
        (
            "published_head",
            json!("6".repeat(40)),
            "is not the latest synced main",
        ),
        (
            "commands",
            json!([{"command":"npm test","exit_code":1}]),
            "must have passed",
        ),
        (
            "acceptance",
            json!({"comment":"Approved"}),
            "each pinned acceptance criterion",
        ),
        (
            "task_version",
            json!(basis["task_version"].as_u64().unwrap() + 1),
            "task_version",
        ),
    ] {
        let mut wrong = decision.clone();
        wrong[key] = value;
        c.refuses(wrong, reason).await;
    }
    // Unrelated work: the delivered change never reached protected main.
    let pair = (DELIVERED.to_owned(), MAIN.to_owned());
    c.held
        .git
        .ancestry
        .lock()
        .unwrap()
        .insert(pair.clone(), false);
    c.refuses(decision.clone(), "original_head_not_in_published_main")
        .await;
    c.held.git.ancestry.lock().unwrap().remove(&pair);
    // Reverted work: main later undid the delivered change.
    let repo = Repo::new();
    let base = repo.write("dashboard.sql", "SELECT false;\n").commit();
    let delivered = repo.write("dashboard.sql", "SELECT true;\n").commit();
    let reverted = repo.write("dashboard.sql", "SELECT false;\n").commit();
    let (_, later) = repo.history(&base, &delivered, &reverted);
    let key = (DELIVERED.to_owned(), MAIN.to_owned());
    let kept = c
        .held
        .git
        .patches
        .lock()
        .unwrap()
        .insert(key.clone(), later);
    let mut reviewed = decision.clone();
    reviewed["reviewed_paths"] = json!({"dashboard.sql":"Cannot override a revert"});
    c.refuses(reviewed, "delivered_change_reverted").await;
    c.refuses(decision.clone(), "delivered_change_reverted")
        .await;
    c.held
        .git
        .patches
        .lock()
        .unwrap()
        .insert(key, kept.unwrap());
    // An outstanding human gate is never decided for the owner.
    c.hold().await;
    c.refuses(decision.clone(), "the task has an owner hold")
        .await;
    c.clear_hold().await;
    // A content edit while acceptance reads Git invalidates the pinned evidence.
    c.refuses_with_change(
        decision,
        &c.held.git.pause_contains,
        async {
            env.recovery.edit_task(|node| {
                node["acceptance_criteria"] = json!("A newly required behavior");
                node["content_revision"] = json!(node["content_revision"].as_u64().unwrap() + 1);
            });
        },
        "pinned acceptance basis changed",
    )
    .await;
    assert!(env.holds_task().await);
}

/// Task f1f50943, the M8 shape: a successful result's own pull request never
/// merged. A repair pull request carried the change to protected main with
/// rewritten commits, and the task's acceptance criteria changed meanwhile.
/// The supervisor re-pins the decision at the current task version with a
/// recorded reason, and the guarded Graph completion expects that version.
#[tokio::test]
async fn a_repair_merge_after_an_acceptance_change_settles_by_explicit_repin() {
    let c = Box::pin(Case::with(transport::ProcessOutcome::Success)).await;
    let env = &c.held.env;
    super::super::replacement::seed_agent_binding(env, &read_only_profile()).await;
    env.recovery.cas.store(true, Ordering::SeqCst);
    // The repair rewrote the commits: main carries DELIVERED, not the retained head.
    assert_ne!(c.held.head, DELIVERED);
    let pinned = c.show().await["basis"].clone();
    assert!(pinned.get("acceptance_basis").is_none(), "{pinned}");
    let pinned_version = pinned["task_version"].as_u64().unwrap();
    // An unchanged basis takes no re-pin.
    let mut unneeded = c.decision(&pinned);
    unneeded["repin_reason"] = json!("Nothing changed.");
    c.refuses(unneeded, "repin_reason applies only").await;

    let criteria = "1. The M8 change is on protected main.\n2. CI is green on main.";
    env.recovery.edit_task(|node| {
        node["acceptance_criteria"] = json!(criteria);
        node["content_revision"] = json!(node["content_revision"].as_u64().unwrap() + 1);
    });
    let shown = c.show().await;
    let basis = &shown["basis"];
    let repin = &basis["acceptance_basis"];
    assert_eq!(repin["kind"], "repinned_to_current_task_version", "{shown}");
    assert_eq!(repin["pinned_task"]["version"], pinned_version);
    assert_eq!(
        repin["pinned_acceptance_criteria"],
        pinned["acceptance_criteria"]
    );
    assert_eq!(basis["task_version"], pinned_version + 1);
    assert_eq!(repin["task"]["version"], basis["task_version"]);
    assert_eq!(
        basis["acceptance_criteria"],
        json!([{"id":"authorized-task-text-1","text":criteria}])
    );
    assert!(repin["action"].as_str().unwrap().contains("repin_reason"));
    assert_eq!(c.decisions().await, 0, "show records nothing");

    // Without a reason the changed basis is refused with the next step.
    let decision = c.decision(basis);
    for reason in ["pinned acceptance basis changed", "repin_reason"] {
        c.refuses(decision.clone(), reason).await;
    }
    let mut decided = decision;
    decided["repin_reason"] = json!(
        "Repair PR #950 carried the M8 change after its migration repair; each current criterion holds on protected main."
    );
    let mut stale = decided.clone();
    stale["task_version"] = json!(pinned_version);
    c.refuses(stale, "read result.delivery.independent.show again")
        .await;

    let (status, accepted) = c.call(Some(decided.clone())).await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    let receipt = &accepted["receipt"];
    let recorded = &receipt["task"]["acceptance_basis"];
    assert_eq!(recorded["reason"], decided["repin_reason"]);
    assert_eq!(recorded["pinned_task"]["version"], pinned_version);
    assert_eq!(
        recorded["acceptance_criteria"],
        basis["acceptance_criteria"]
    );
    assert!(recorded.get("action").is_none(), "{recorded}");
    assert_eq!(
        receipt["task"]["expected"]["version"],
        basis["task_version"]
    );
    assert_eq!(receipt["original"]["outcome"], "success");
    assert_eq!(receipt["provenance"]["delivered_head"], DELIVERED);
    assert_eq!(receipt["acceptance"], decided["acceptance"]);
    assert_eq!(accepted["settlement"]["disposition"], "confirmed");
    assert!(!env.holds_task().await);
    {
        let bodies = env.bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(
            bodies[0]["operations"],
            json!([{"op":"update_node","id":c.task,"expected_version":basis["task_version"],
                "patch":{"task_state":"completed"}}])
        );
    }
    let (status, replayed) = c.call(Some(decided)).await;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    assert_eq!(replayed, accepted);
    assert_eq!(c.decisions().await, 1);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
}

async fn workspace_source(c: &Case, access: &str) -> Uuid {
    let (home, sibling, repository) = (
        c.subject["project_id"]
            .as_str()
            .unwrap()
            .parse::<Uuid>()
            .unwrap(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
        VALUES($1,1,jsonb_build_object('enabled',true,'repository_id',$2::text,'repository_binding_generation',1),1,'{}')")
        .bind(sibling).bind(repository.to_string()).execute(&c.pool).await.unwrap();
    sqlx::query("INSERT INTO task_workspace_sources(home_project_id,task_id,target_project_id,project_revision,
        repository_id,binding_generation,commit_oid,access,state) VALUES($1,$2,$3,1,$4,1,repeat('d',40),$5,'approved')")
        .bind(home).bind(c.task).bind(sibling).bind(repository).bind(access).execute(&c.pool).await.unwrap();
    sqlx::query("INSERT INTO task_workspace_git_grants(attempt_id,home_project_id,task_id,target_project_id,project_revision,
        repository_id,binding_generation,commit_oid,access,task_ref,checkout_head)
        VALUES($1,$2,$3,$4,1,$5,1,repeat('d',40),$7,$6,repeat('d',40))")
        .bind(c.held.env.report.binding.attempt_id).bind(home).bind(c.task).bind(sibling).bind(repository)
        .bind(format!("refs/heads/aq/{}", c.task)).bind(access).execute(&c.pool).await.unwrap();
    sibling
}

fn no_change_decision(c: &Case, basis: &Value) -> Value {
    let mut decision = c.decision(basis);
    decision["no_change"] = json!(true);
    let main = basis.get("published_head").cloned().unwrap_or(json!(MAIN));
    decision["published_head"] = main.clone();
    decision["delivered_base"] = main.clone();
    decision["delivered_head"] = main;
    decision["reason"] =
        json!("The verification result fulfills every criterion without changing source.");
    decision
}

/// The verifier ran on synced main with only its Home checkout. No
/// workspace-source rows or changed commit range are needed, even when a
/// later independent change overlaps a path the verifier reviewed.
#[tokio::test]
async fn no_change_home_only_verifier_accepts_without_abandon_or_patch_survival() {
    for overlapping_later_edit in [false, true] {
        let c = Box::pin(Case::with_report(transport::ProcessOutcome::Success, true)).await;
        let env = &c.held.env;
        super::super::replacement::seed_agent_binding(env, &read_only_profile()).await;
        env.recovery.cas.store(true, Ordering::SeqCst);
        let original = c.original().await;
        if !overlapping_later_edit {
            // The verifier's unchanged pushed head is exactly synced main.
            let mut main = c.main().await;
            main.head = c.held.base.clone();
            main.retention_handle = Uuid::new_v4();
            main.synced_at_ms = NOW + 1;
            env.f.time.store((NOW + 1) as i64, Ordering::SeqCst);
            main_sync::record(&c.pool, &main, NOW + 1).await.unwrap();
            *c.forge.head.lock().unwrap() = main.head.clone();
            *c.forge.status_head.lock().unwrap() = main.head;
        }
        if overlapping_later_edit {
            let repo = Repo::new();
            let base = repo.write("dashboard.sql", "SELECT false;\n").commit();
            let delivered = repo.write("dashboard.sql", "SELECT true;\n").commit();
            let main = repo
                .write("dashboard.sql", "SELECT true AS ready;\n")
                .commit();
            let (_, later) = repo.history(&base, &delivered, &main);
            c.held
                .git
                .patches
                .lock()
                .unwrap()
                .insert((DELIVERED.into(), MAIN.into()), later);
        }
        let basis = c.show().await["basis"].clone();
        assert_eq!(basis["no_change"]["kind"], "no_change_workspace");
        assert_eq!(basis["no_change"]["sources"].as_object().unwrap().len(), 1);
        if overlapping_later_edit {
            // A change-range decision still needs the path review it names.
            // The verifier's explicit no-change decision has no such range.
            c.refuses(c.decision(&basis), "reviewed_paths").await;
        }
        let decision = no_change_decision(&c, &basis);
        let offset = c.held.git.requests.lock().unwrap().len();
        let (status, accepted) = c.call(Some(decision.clone())).await;
        assert_eq!(status, StatusCode::OK, "{accepted}");
        assert_eq!(
            accepted["receipt"]["attempt_disposition"],
            "accepted_no_change"
        );
        assert_eq!(
            accepted["receipt"]["provenance"]["change"],
            basis["no_change"]
        );
        assert_eq!(accepted["settlement"]["disposition"], "confirmed");
        assert!(!env.holds_task().await);
        assert_eq!(c.original().await, original);
        assert_eq!(c.call(Some(decision)).await, (status, accepted));
        assert_eq!(env.writes.load(Ordering::SeqCst), 1);
        let abandoned: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM profiled_stopped_dispositions WHERE attempt_id=$1",
        )
        .bind(env.report.binding.attempt_id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(abandoned, 0);
        let requests = c.held.git.requests.lock().unwrap();
        assert!(
            requests[offset..]
                .iter()
                .all(|r| !matches!(r["operation"].as_str(), Some("diff" | "diff.patch"))),
            "{:?}",
            &requests[offset..]
        );
    }
}

#[tokio::test]
async fn no_change_home_only_refusals_name_missing_report_and_workspace_evidence() {
    for (outcome, no_change, field) in [
        (transport::ProcessOutcome::Failed, true, "report.outcome"),
        (
            transport::ProcessOutcome::Success,
            false,
            "report.conclusion",
        ),
    ] {
        let c = Box::pin(Case::with_report(outcome, no_change)).await;
        let basis = c.show().await["basis"].clone();
        c.refuses(no_change_decision(&c, &basis), field).await;
    }
    let c = Box::pin(Case::with_report(transport::ProcessOutcome::Success, true)).await;
    let basis = c.show().await["basis"].clone();
    let mut unspecified = no_change_decision(&c, &basis);
    unspecified.as_object_mut().unwrap().remove("no_change");
    c.refuses(unspecified, "no_change must be true").await;
    let inserted = sqlx::query(
        "INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head)
        VALUES($1,$2,$3,repeat('4',40)) ON CONFLICT(report_id) DO UPDATE SET head=EXCLUDED.head",
    )
    .bind(c.held.env.report.report_id)
    .bind(c.held.env.report.binding.attempt_id)
    .bind(format!("refs/heads/aq/{}", c.task))
    .execute(&c.pool)
    .await
    .unwrap();
    assert_eq!(inserted.rows_affected(), 1);
    c.refuses(no_change_decision(&c, &basis), "no_change.sources")
        .await;
}

/// Workers write `Changes: none` as one field of an inline conclusion, in
/// any position and separated by `;` or line breaks (task 363a2982). A
/// conclusion that reports a change, or has no Changes field, is refused with
/// the expected field form.
#[tokio::test]
async fn no_change_accept_reads_an_inline_changes_none_field() {
    for conclusion in [
        "Outcome: done; Changes: none; Final tree matches attempt base",
        "Outcome: done\nChanges: none; Checks: verification passed; Limits: none",
        "Outcome: done; Checks: verification passed; Changes: none",
    ] {
        let c = Box::pin(Case::concluding(
            transport::ProcessOutcome::Success,
            Some(conclusion),
        ))
        .await;
        let env = &c.held.env;
        super::super::replacement::seed_agent_binding(env, &read_only_profile()).await;
        env.recovery.cas.store(true, Ordering::SeqCst);
        let basis = c.show().await["basis"].clone();
        assert_eq!(
            basis["no_change"]["kind"], "no_change_workspace",
            "{conclusion:?}: {basis}"
        );
        let (status, accepted) = c.call(Some(no_change_decision(&c, &basis))).await;
        assert_eq!(status, StatusCode::OK, "{conclusion:?}: {accepted}");
        assert_eq!(
            accepted["receipt"]["attempt_disposition"],
            "accepted_no_change"
        );
    }
    for conclusion in [
        "Outcome: done; Changes: edited dashboard.sql; Checks: verification passed",
        "Outcome: done; Final tree matches attempt base",
    ] {
        let c = Box::pin(Case::concluding(
            transport::ProcessOutcome::Success,
            Some(conclusion),
        ))
        .await;
        let basis = c.show().await["basis"].clone();
        c.refuses(
            no_change_decision(&c, &basis),
            // The JSON detail escapes the quoted field form.
            r#"include the field \"Changes: none\""#,
        )
        .await;
    }
}

#[tokio::test]
async fn supervisor_accepts_no_change_read_share_and_completes_with_evidence() {
    // Include the real failure shape: no retained pushed result head.
    for missing_head in [false, true] {
        let c = Box::pin(Case::with_report(transport::ProcessOutcome::Success, true)).await;
        let sibling = workspace_source(&c, "read").await;
        let env = &c.held.env;
        super::super::replacement::seed_agent_binding(env, &read_only_profile()).await;
        env.recovery.cas.store(true, Ordering::SeqCst);
        if !missing_head {
            sqlx::query(
                "INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head)
                VALUES($1,$2,$3,$4) ON CONFLICT(report_id) DO UPDATE SET head=EXCLUDED.head",
            )
            .bind(env.report.report_id)
            .bind(env.report.binding.attempt_id)
            .bind(format!("refs/heads/aq/{}", c.task))
            .bind(&c.held.base)
            .execute(&c.pool)
            .await
            .unwrap();
        }
        let original = c.original().await;
        let basis = c.show().await["basis"].clone();
        assert_eq!(basis["no_change"]["kind"], "no_change_workspace");
        assert_eq!(
            basis["no_change"]["sources"][sibling.to_string()]["changed"],
            false
        );
        let decision = no_change_decision(&c, &basis);
        let mut incomplete = decision.clone();
        incomplete["acceptance"] = json!({});
        c.refuses(incomplete, "criterion evidence").await;
        for field in ["delivered_base", "delivered_head"] {
            let mut changed_range = decision.clone();
            changed_range[field] = json!(c.held.base);
            c.refuses(changed_range, "three exact commit IDs").await;
        }
        let mut failing = decision.clone();
        failing["commands"][0]["exit_code"] = json!(1);
        c.refuses(failing, "every CI command").await;
        let mut wrong_main = decision.clone();
        wrong_main["published_head"] = json!("e".repeat(40));
        wrong_main["delivered_base"] = wrong_main["published_head"].clone();
        wrong_main["delivered_head"] = wrong_main["published_head"].clone();
        c.refuses(wrong_main, "latest synced main").await;
        let other =
            common::supervisor::supervisor_token(&env.f.state, &c.pool, Some(sibling)).await;
        let mut params = c.subject.clone();
        params
            .as_object_mut()
            .unwrap()
            .extend(decision.as_object().unwrap().clone());
        let (status, refused) = common::supervisor::supervised(
            &c.machine,
            &other,
            "result.delivery.independent.accept",
            params,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
        let (status, accepted) = c.call(Some(decision.clone())).await;
        assert_eq!(status, StatusCode::OK, "{accepted}");
        assert_eq!(
            accepted["receipt"]["attempt_disposition"],
            "accepted_no_change"
        );
        assert_eq!(accepted["receipt"]["reviewer"]["kind"], "supervisor");
        assert_eq!(
            accepted["receipt"]["provenance"]["change"],
            basis["no_change"]
        );
        assert_eq!(accepted["receipt"]["acceptance"], decision["acceptance"]);
        assert_eq!(accepted["settlement"]["disposition"], "confirmed");
        assert_eq!(
            accepted["settlement"]["evidence"]["report"],
            accepted["receipt"]["original"]["report"]
        );
        assert_eq!(
            accepted["settlement"]["evidence"]["independent_delivery"],
            decision["operation_id"]
        );
        assert!(!env.holds_task().await);
        assert_eq!(env.writes.load(Ordering::SeqCst), 1);
        assert_eq!(c.held.decision().await.as_deref(), Some("completed"));
        assert_eq!(c.original().await, original);
        assert_eq!(c.call(Some(decision)).await, (status, accepted));
        assert_eq!(env.writes.load(Ordering::SeqCst), 1);
        let abandoned: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM profiled_stopped_dispositions WHERE attempt_id=$1",
        )
        .bind(env.report.binding.attempt_id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(abandoned, 0);
        assert!(!c.held.git.operations().contains(&"diff.patch".into()));
    }
}

#[tokio::test]
async fn no_change_accept_refuses_changed_home_failed_report_and_missing_workspace_input() {
    for (outcome, no_change, field) in [
        (
            transport::ProcessOutcome::Success,
            false,
            "report.conclusion",
        ),
        (transport::ProcessOutcome::Failed, true, "report.outcome"),
    ] {
        let c = Box::pin(Case::with_report(outcome, no_change)).await;
        workspace_source(&c, "read").await;
        let basis = json!({"repository_id":admitted(&c.held.env).await.repository_id,
            "attempt_id":c.held.env.report.binding.attempt_id,"assignment_generation":c.held.env.report.binding.assignment_generation,
            "task_version":c.held.env.expected_version,"acceptance_criteria":[{"id":"criterion-1"}]});
        c.refuses(no_change_decision(&c, &basis), field).await;
    }

    let c = Box::pin(Case::with_report(transport::ProcessOutcome::Success, true)).await;
    let sibling = workspace_source(&c, "read").await;
    let basis = c.show().await["basis"].clone();
    let decision = no_change_decision(&c, &basis);
    sqlx::query("UPDATE task_workspace_sources SET state='pending' WHERE target_project_id=$1")
        .bind(sibling)
        .execute(&c.pool)
        .await
        .unwrap();
    c.refuses(decision.clone(), "no_change.sources").await;
    sqlx::query("UPDATE task_workspace_sources SET state='approved' WHERE target_project_id=$1")
        .bind(sibling)
        .execute(&c.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head)
        VALUES($1,$2,$3,repeat('4',40)) ON CONFLICT(report_id) DO UPDATE SET head=EXCLUDED.head",
    )
    .bind(c.held.env.report.report_id)
    .bind(c.held.env.report.binding.attempt_id)
    .bind(format!("refs/heads/aq/{}", c.task))
    .execute(&c.pool)
    .await
    .unwrap();
    c.refuses(decision, "no_change.sources").await;
}

#[tokio::test]
async fn no_change_accept_rechecks_workspace_after_ci_and_refuses_changed_sibling() {
    let c = Box::pin(Case::with_report(transport::ProcessOutcome::Success, true)).await;
    let sibling = workspace_source(&c, "read").await;
    let basis = c.show().await["basis"].clone();
    let decision = no_change_decision(&c, &basis);
    c.refuses_with_change(
        decision.clone(),
        &c.forge.pause_status,
        async {
            sqlx::query(
                "UPDATE task_workspace_sources SET state='pending' WHERE target_project_id=$1",
            )
            .bind(sibling)
            .execute(&c.pool)
            .await
            .unwrap();
        },
        "no_change.sources",
    )
    .await;
    let c = Box::pin(Case::with_report(transport::ProcessOutcome::Success, true)).await;
    let basis = c.show().await["basis"].clone();
    let decision = no_change_decision(&c, &basis);
    let sibling = workspace_source(&c, "write").await;
    sqlx::query("INSERT INTO task_workspace_result_sources(attempt_id,target_project_id,result_head,status,recorded_at_ms)
        VALUES($1,$2,repeat('e',40),'pushed',1)")
        .bind(c.held.env.report.binding.attempt_id).bind(sibling).execute(&c.pool).await.unwrap();
    c.refuses(decision, "no_change.sources").await;
}
