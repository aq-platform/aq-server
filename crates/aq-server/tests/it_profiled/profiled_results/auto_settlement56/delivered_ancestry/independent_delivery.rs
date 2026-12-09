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
    path: String,
    task: Uuid,
}

impl Case {
    async fn new() -> Self {
        let held = Box::pin(granted_with(transport::ProcessOutcome::Failed)).await;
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
        let path = format!(
            "/api/projects/{}/results/{report}/revisions/{revision}/delivery/independent",
            held.env.f.selection.lineage.project_id
        );
        let task = held.env.f.selection.lineage.task_id;
        Self {
            held,
            pool,
            path,
            task,
        }
    }

    async fn call(&self, input: Option<Value>) -> (StatusCode, Value) {
        let request = axum::http::Request::builder()
            .method(if input.is_some() { "POST" } else { "GET" })
            .uri(&self.path)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                input.map(|v| v.to_string()).unwrap_or_default(),
            ))
            .unwrap();
        let response = human_results::routes()
            .with_state(self.held.env.f.state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 262144)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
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
            "SELECT r.report_bytes,to_jsonb(p) FROM profiled_result_reports r
             JOIN delivery_pushed_results p USING(report_id) WHERE r.report_id=$1",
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

    /// Refused with `reason`, and nothing recorded, sent or released.
    async fn refuses(&self, decision: Value, reason: &str) {
        let (status, out) = self.call(Some(decision)).await;
        assert!(
            matches!(status, StatusCode::CONFLICT | StatusCode::BAD_REQUEST),
            "{reason}: {status} {out}"
        );
        assert!(out.to_string().contains(reason), "{reason}: {out}");
        assert_eq!(self.decisions().await, 0);
        assert_eq!(self.held.env.writes.load(Ordering::SeqCst), 0);
        assert!(self.held.env.holds_task().await);
    }
}

#[tokio::test]
async fn a_failed_holding_attempt_is_superseded_by_independent_delivery_once() {
    let c = Box::pin(Case::new()).await;
    let env = &c.held.env;
    let state = &env.f.state;
    let original = c.original().await;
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
    assert_eq!(receipt["provenance"]["delivered_head"], DELIVERED);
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

    // After a restart the completion sweep finds the due intent and finishes it.
    let next: i64 = sqlx::query_scalar(
        "SELECT next_graph_check_at_ms FROM profiled_auto_settlements WHERE report_id=$1",
    )
    .bind(env.report.report_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    env.f.time.store(next, Ordering::SeqCst);
    env.recovery.write_status.store(200, Ordering::SeqCst);
    let mut after = None;
    aq_server::profiled_execution::expiry::check_graph_completion(state, &mut after)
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
        main_sync::OfferAncestry::of_completed(&c.pool, git, Uuid::new_v4(), vec![c.task])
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
    c.refuses(decision.clone(), "delivered_change_reverted")
        .await;
    c.held
        .git
        .patches
        .lock()
        .unwrap()
        .insert(key, kept.unwrap());
    // An outstanding human gate is never decided for the owner.
    let lineage = &env.f.selection.lineage;
    sqlx::query("INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at) VALUES($1,$2,1,$3,'lineage_retry_budget_exhausted',$4,'held for the owner',to_timestamp($5))")
        .bind(Uuid::new_v4()).bind(c.task).bind(lineage.project_id)
        .bind(env.report.binding.attempt_id).bind(NOW as f64 / 1000.0)
        .execute(&c.pool).await.unwrap();
    c.refuses(decision.clone(), "the task has an owner hold")
        .await;
    sqlx::query("UPDATE task_holds SET cleared_at=now(),cleared_by='task_closed' WHERE task_id=$1")
        .bind(c.task)
        .execute(&c.pool)
        .await
        .unwrap();
    // A content edit of the task after the attempt pinned it is stale evidence.
    env.recovery.edit_task(|node| {
        node["acceptance_criteria"] = json!("A newly required behavior");
        node["content_revision"] = json!(node["content_revision"].as_u64().unwrap() + 1);
    });
    c.refuses(decision, "pinned acceptance basis changed").await;
}
