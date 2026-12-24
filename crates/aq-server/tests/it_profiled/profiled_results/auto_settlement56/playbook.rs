use super::*;
use aq_server::{
    playbooks::domain::delivery_decisions::Settled,
    profiled_execution::settlement::{complete_by_playbook, return_by_playbook},
};

async fn auto_env(delivery: &str, status: axum::http::StatusCode) -> AutoEnv {
    let (f, _, report) = Box::pin(prepare_with_policy_checks(
        true,
        true,
        None,
        false,
        Some(default_policy(delivery)),
        true,
    ))
    .await;
    finish_auto_env(f, report, status, ReportSource::Pushed { changed: true }).await
}

async fn record_merge(env: &AutoEnv) {
    let lineage = &env.f.selection.lineage;
    let target: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object(
        'git',jsonb_build_object('repository_id',execution_spec#>'{source,repository_id}',
            'binding_generation',execution_spec#>'{source,repository_binding_generation}'),
        'github',jsonb_build_object('owner','test','name','repo'),'default_branch','main')
        FROM profiled_launches WHERE attempt_id=$1",
    )
    .bind(env.report.binding.attempt_id)
    .fetch_one(&env.f.db.pool().await)
    .await
    .unwrap();
    sqlx::query("INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,attempt_id,result_id,pull_request,target,target_ref,expected_head_sha,merge_sha,observed_at_ms)
                 VALUES($1,$2,$3,$4,$5,1,$8,'refs/heads/main',$6,repeat('8',40),$7)")
        .bind(Uuid::new_v4()).bind(lineage.project_id).bind(lineage.task_id)
        .bind(env.report.binding.attempt_id).bind(env.report.report_id).bind(&env.checkpoint)
        .bind(NOW as i64).bind(target).execute(&env.f.db.pool().await).await.unwrap();
}

async fn complete(env: &AutoEnv) -> Settled {
    complete_by_playbook(&env.f.state, env.report.report_id)
        .await
        .unwrap()
}
async fn send_back(env: &AutoEnv, reason: &str) -> Settled {
    return_by_playbook(&env.f.state, env.report.report_id, reason)
        .await
        .unwrap()
}

#[tokio::test]
async fn work_complete_completes_on_the_graph_receipt_and_releases_the_claim_once() {
    // The playbook's decision completes after the merge, through the Graph receipt.
    let env = auto_env("required", axum::http::StatusCode::OK).await;
    record_merge(&env).await;
    assert!(env.holds_task().await);
    assert_eq!(complete(&env).await, Settled::Completed);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    check_graph_completion(&env);
    assert!(
        !env.holds_task().await,
        "the validated receipt releases the claim"
    );
    assert_eq!(
        settlement_row(&env.f, env.report.report_id).await.0,
        "confirmed"
    );
    // A replay answers the same and writes nothing; a return is refused.
    assert_eq!(complete(&env).await, Settled::Completed);
    assert_eq!(send_back(&env, "policy").await, Settled::Stale);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_graph_version_conflict_is_stale_and_never_dispatched_again() {
    let env = auto_env("not_required", axum::http::StatusCode::CONFLICT).await;
    record_merge(&env).await;
    assert_eq!(complete(&env).await, Settled::Stale);
    check_version_conflict(&env).await;
    assert_eq!(complete(&env).await, Settled::Stale);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert!(env.holds_task().await);
}

/// A delivered result whose attempt retained its JSON startup projection, on
/// a Graph that applies a write only at the task's current version.
async fn compare_and_set_env() -> AutoEnv {
    let (f, _, report) = Box::pin(prepare_with_policy_checks(
        true,
        true,
        None,
        true,
        Some(default_policy("not_required")),
        true,
    ))
    .await;
    let env = finish_auto_env(
        f,
        report,
        axum::http::StatusCode::OK,
        ReportSource::Pushed { changed: true },
    )
    .await;
    record_merge(&env).await;
    env.recovery.cas.store(true, Ordering::SeqCst);
    env
}

/// Live 2026-11-29 (#356): the owner ran `task.reprioritize` and
/// `task.route.set` on a task whose result was in delivery. Both only edit
/// Graph metadata, yet they moved the task's version, and the completion
/// against the attempt's pinned version was refused. A metadata edit is not
/// a change of what the result was made against.
#[tokio::test]
async fn a_priority_or_route_edit_during_delivery_does_not_block_completion() {
    let env = compare_and_set_env().await;
    env.recovery
        .edit_task(|node| node["metadata"] = json!({"aq:priority": 50}));
    env.recovery.edit_task(|node| {
        node["metadata"]["aq:route"] = json!({"class":"deep-high","source":"owner"});
        node["labels"] = json!(["urgent"]);
    });
    assert_eq!(complete(&env).await, Settled::Completed);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    let operation = env.bodies.lock().unwrap()[0]["operations"][0].clone();
    assert_eq!(
        operation["expected_version"],
        json!(env.expected_version + 2)
    );
    assert_eq!(operation["patch"], json!({"task_state":"completed"}));
    assert_eq!(
        settlement_row(&env.f, env.report.report_id).await.0,
        "confirmed",
        "the receipt of the current version is validated"
    );
    assert!(!env.holds_task().await, "the receipt releases the claim");
    assert_eq!(complete(&env).await, Settled::Completed);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
}

/// Scoped playbooks S8 gained an incoming dependency during protected delivery.
/// A stale write here would freeze the refusal even after the prerequisite finished.
#[tokio::test]
async fn verified_merge_waits_for_a_new_prerequisite_before_its_first_write() {
    let env = compare_and_set_env().await;
    env.recovery.edit_task(|node| {
        node["content_revision"] = json!(node["content_revision"].as_u64().unwrap() + 1);
    });
    {
        let mut graph = env.recovery.context.lock().unwrap();
        let mut prerequisite = graph["node"].clone();
        prerequisite["id"] = json!(Uuid::new_v4());
        graph["edges"] = json!([{"id":Uuid::new_v4(),"workspace_id":prerequisite["workspace_id"],
            "source":prerequisite["id"],"target":graph["node"]["id"],"edge_type":"blocks",
            "description":null,"source_revision":null,"target_revision":null,"version":1,
            "deleted":false,"created_at":"2026-11-01T00:00:00Z"}]);
        graph["nodes"] = json!([prerequisite]);
    }
    assert_eq!(complete(&env).await, Settled::Pending);
    assert!(env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    env.recovery.context.lock().unwrap()["nodes"][0]["task_state"] = json!("completed");
    assert_eq!(complete(&env).await, Settled::Completed);
    assert_eq!(complete(&env).await, Settled::Completed);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert!(!env.holds_task().await);
}

#[tokio::test]
async fn a_content_edit_during_delivery_still_refuses_with_a_version_conflict_once() {
    let env = compare_and_set_env().await;
    env.recovery.edit_task(|node| {
        node["body"] = json!("A different task now");
        node["content_revision"] = json!(node["content_revision"].as_u64().unwrap() + 1);
    });
    assert_eq!(complete(&env).await, Settled::Stale);
    let operation = env.bodies.lock().unwrap()[0]["operations"][0].clone();
    assert_eq!(
        operation["expected_version"],
        json!(env.expected_version),
        "the pinned version is sent, and Graph refuses it"
    );
    check_version_conflict(&env).await;
    // Held once: a replay never dispatches the stale version again.
    assert_eq!(complete(&env).await, Settled::Stale);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    check_version_conflict(&env).await;
    assert!(env.holds_task().await);
}

#[tokio::test]
async fn a_superseded_report_is_never_completed_or_returned() {
    let env = auto_env("not_required", axum::http::StatusCode::OK).await;
    let auth = context(&env.f).await;
    let mut correction = env.report.clone();
    correction.report_id = Uuid::new_v4();
    correction.operation_id = Uuid::new_v4();
    correction.supersedes = Some(env.report.report_id);
    results::record(&env.f.state, &auth, &correction)
        .await
        .unwrap();
    check_stale_decision(&env).await;
    // Recording decided nothing and a stale decision writes no row.
    assert_eq!(settlement_rows(&env.f, env.report.report_id).await, 0);
}

#[tokio::test]
async fn a_cancelled_attempt_is_never_completed_or_returned() {
    let env = auto_env("not_required", axum::http::StatusCode::OK).await;
    aq_server::profiled_execution::cancellation::cancel(
        &env.f.state,
        env.report.binding.attempt_id,
        Uuid::new_v4(),
        "owner cancel before the playbook decides",
    )
    .await
    .unwrap();
    check_stale_decision(&env).await;
}

#[tokio::test]
async fn work_return_retries_a_contended_settlement_for_the_same_result() {
    use std::time::Duration;

    let env = auto_env("not_required", axum::http::StatusCode::OK).await;
    let pool = env.f.db.pool().await;
    let report_id = env.report.report_id;
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,56))")
        .bind(format!("aq-auto-settlement:{report_id}"))
        .execute(&mut *lock)
        .await
        .unwrap();
    let backend_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await
        .unwrap();
    let unlock_after_timeout = async {
        let waiting = || {
            sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE NOT granted AND locktype='advisory' AND $1=ANY(pg_blocking_pids(pid)))")
                .bind(backend_pid)
                .fetch_one(&pool)
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            while !waiting().await.unwrap() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // Keep the lock through the first timeout. The return will
            // have to open a new transaction once the lock is released.
            tokio::time::sleep(Duration::from_millis(520)).await;
        })
        .await
        .unwrap();
        lock.commit().await.unwrap();
    };
    let (_, outcome) = tokio::join!(unlock_after_timeout, send_back(&env, "policy"));
    assert_eq!(outcome, Settled::Returned);
    assert_eq!(settlement_row(&env.f, report_id).await.0, "rework_required");
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    assert!(env.holds_task().await);
}

#[tokio::test]
async fn delivery_return_leaves_a_host_refusal_and_a_moved_head_held() {
    use aq_delivery::retained_publication::HOST_REFUSAL_HOLD;

    let env = auto_env("not_required", axum::http::StatusCode::OK).await;
    let pool = env.f.db.pool().await;
    let report = env.report.report_id;
    let task = env.f.selection.lineage.task_id;
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms)
         VALUES($1,$2,'held',$3,$4)",
    )
    .bind(report)
    .bind(task)
    .bind(HOST_REFUSAL_HOLD)
    .bind(NOW as i64)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(send_back(&env, "checks_failed").await, Settled::Stale);
    sqlx::query("UPDATE delivery_decisions SET reason=$2 WHERE result_id=$1")
        .bind(report)
        .bind(aq_delivery::commands::PR_HEAD_HOLD)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(send_back(&env, "checks_failed").await, Settled::Stale);
    assert!(env.holds_task().await);
}

#[tokio::test]
async fn delivery_return_cannot_release_a_predecessor_with_an_exhausted_retry_budget() {
    use aq_admission::transport::ProcessOutcome;
    use aq_server::{
        playbooks::{domain::delivery_decisions, host_adapters::ServerSettlement},
        profiled_execution::replacement::{self, Assessment},
    };

    let env = Box::pin(owner_retry::held_retry_env(ProcessOutcome::Failed)).await;
    let pool = env.f.db.pool().await;
    let task = env.f.selection.lineage.task_id;
    let attempt = env.report.binding.attempt_id;
    super::replacement::seed_native_offer_clock(&pool, attempt).await;

    let port = ServerSettlement(env.f.state.clone());
    let input = json!({"reason":"checks_failed","update_from_main":false});
    let work_return = || {
        delivery_decisions::settle(
            &port,
            &pool,
            || Ok(NOW as i64),
            "work.return",
            &input,
            (task, env.report.report_id),
        )
    };
    assert_eq!(work_return().await.unwrap().outcome, "returned");
    let assess = || replacement::assess_task(&env.f.state, task, NOW + 1);
    let previously_admitted = assess().await.unwrap();
    let candidate = previously_admitted.replacement().unwrap();
    assert!(candidate.needs_release);

    let settings = aq_role_settings::settings(&pool).await.unwrap();
    let mut defaults = settings.selection_defaults;
    defaults.max_attempts = 1;
    let edit = aq_role_settings::Writer::new(&pool, env.f.actor, NOW as i64)
        .edit(settings.selection_defaults_revision, Uuid::new_v4());
    aq_role_settings::save_selection_defaults(edit, &defaults)
        .await
        .unwrap();

    let exhausted = "lineage_retry_budget_exhausted";
    assert_eq!(work_return().await.unwrap().outcome, "returned");
    assert_eq!(assess().await.unwrap(), Assessment::Blocked(exhausted));
    assert!(
        replacement::release(&env.f.state, task, candidate)
            .await
            .is_err()
    );
    assert!(env.holds_task().await);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );

    let approval = aq_machine_control::holds::Override {
        operation_id: Uuid::new_v4(),
        attempt_id: attempt,
        hold_code: exhausted.into(),
        reason: "Owner authorized another attempt".into(),
        actor: "owner@localhost".into(),
        recorded_at_ms: NOW as i64 + 1,
        spent_microunits: None,
    };
    let mut conn = pool.acquire().await.unwrap();
    aq_machine_control::holds::record_override(&mut conn, task, &approval, (env.f.state.clock)())
        .await
        .unwrap();
    drop(conn);
    assert!(assess().await.unwrap().replacement().is_some());
}

#[tokio::test]
async fn delivery_return_leaves_a_legacy_actorless_result_and_owner_draft_held() {
    use aq_delivery::result_guard::{ACTORLESS_LINEAGE, OWNER_DRAFT};

    let env = auto_env("not_required", axum::http::StatusCode::OK).await;
    let pool = env.f.db.pool().await;
    let prior = Uuid::new_v4();
    let attempt = env.report.binding.attempt_id;
    let report = env.report.report_id;
    let task = env.f.selection.lineage.task_id;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,kind,state,holds_task)
        SELECT $2,task_id,node_id,$3,$4,kind,state,false FROM execution_attempts WHERE attempt_id=$1")
        .bind(attempt).bind(prior).bind(Uuid::new_v4()).bind(Uuid::new_v4())
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO profiled_launches
        SELECT (jsonb_populate_record(NULL::profiled_launches,to_jsonb(l)||
            jsonb_build_object('attempt_id',$2::uuid,'offer_expires_at_ms',l.offer_expires_at_ms-1))).*
        FROM profiled_launches l WHERE l.attempt_id=$1")
        .bind(attempt).bind(prior).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();

    assert_eq!(send_back(&env, "checks_failed").await, Settled::Stale);
    let mut db = pool.acquire().await.unwrap();
    let (held, reason) = aq_playbook_domain::delivery_store::result_wait(&mut db, attempt)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((held, reason.as_deref()), (report, Some(ACTORLESS_LINEAGE)));

    // A held draft still blocks a return after the PR becomes ready or the
    // forge is unavailable. Only an owner action can clear its protection.
    sqlx::query("UPDATE delivery_decisions SET reason=$2 WHERE result_id=$1")
        .bind(report)
        .bind(OWNER_DRAFT)
        .execute(&mut *db)
        .await
        .unwrap();
    drop(db);
    for reason in ["checks_failed", "merge_conflict"] {
        assert_eq!(send_back(&env, reason).await, Settled::Stale);
    }
    let attempts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    let reworked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_auto_settlements WHERE report_id=$1 AND disposition='rework_required')",
    ).bind(report).fetch_one(&pool).await.unwrap();
    assert_eq!(attempts, 2);
    assert!(!reworked);
    assert!(env.holds_task().await);
}

/// Task 0890c907-cb15-4970-91bc-20261210e032: a supervisor's `task.retry`
/// (it runs under its approving owner) released the cancelled attempt; an
/// offer published after the release expired unclaimed, and the next offer
/// replaced the released attempt. The guard read the unclaimed offer as the predecessor and held the
/// replacement's result as `actorless_lineage`. The replacement's selection
/// decision names the attempt it replaced, and the retry released that one.
#[tokio::test]
async fn a_replacement_of_an_attempt_a_recorded_retry_released_is_not_held_actorless() {
    use aq_delivery::result_guard::ACTORLESS_LINEAGE;

    let env = auto_env("not_required", axum::http::StatusCode::OK).await;
    let pool = env.f.db.pool().await;
    let (released, unclaimed) = (Uuid::new_v4(), Uuid::new_v4());
    let attempt = env.report.binding.attempt_id;
    let report = env.report.report_id;
    let task = env.f.selection.lineage.task_id;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    // Launch order: the released attempt, the unclaimed offer, the replacement.
    for (prior, before) in [(released, 2_i64), (unclaimed, 1)] {
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,kind,state,holds_task)
            SELECT $2,task_id,node_id,$3,$4,kind,state,false FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt).bind(prior).bind(Uuid::new_v4()).bind(Uuid::new_v4())
            .execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO profiled_launches
            SELECT (jsonb_populate_record(NULL::profiled_launches,to_jsonb(l)||
                jsonb_build_object('attempt_id',$2::uuid,'offer_expires_at_ms',l.offer_expires_at_ms-$3))).*
            FROM profiled_launches l WHERE l.attempt_id=$1")
            .bind(attempt).bind(prior).bind(before).execute(&mut *tx).await.unwrap();
    }
    sqlx::query(
        "UPDATE intelligence_decisions d SET decision=d.decision||jsonb_build_object('inputs',
           COALESCE(d.decision->'inputs','{}')||jsonb_build_object('replacement',
             jsonb_build_object('predecessor_attempt_id',$2::text)))
         FROM profiled_launches l WHERE l.attempt_id=$1 AND d.decision_id=l.decision_id",
    )
    .bind(attempt)
    .bind(released)
    .execute(&mut *tx)
    .await
    .map(|done| assert_eq!(done.rows_affected(), 1))
    .unwrap();
    // The retry's receipt: its intent names the released attempt.
    let operation = Uuid::new_v4();
    let digest = format!("sha256:{}", "a".repeat(64));
    sqlx::query("INSERT INTO dashboard_operations(
        operation_id,principal_id,owner_id,kind,scope,request_digest,disposition,response,created_at,updated_at)
        VALUES($1,$2,$2,'task.retry','{}',$3,'confirmed',
            jsonb_build_object('operation_id',$1::text,'request_digest',$3::text,'disposition','confirmed','scope','{}'::jsonb),
            to_timestamp(1),to_timestamp(1))")
        .bind(operation).bind(env.f.actor).bind(digest).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO owner_task_retry_intents(
        operation_id,project_id,project_revision,task_id,predecessor,request,next_check_at,released_at)
        VALUES($1,$2,1,$3,$4,'{}',to_timestamp(1),to_timestamp(1))")
        .bind(operation).bind(env.f.selection.lineage.project_id).bind(task).bind(released)
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();

    assert_eq!(send_back(&env, "policy").await, Settled::Returned);
    let reason: Option<Option<String>> = sqlx::query_scalar(
        "SELECT reason FROM delivery_decisions WHERE result_id=$1 AND decision='held'",
    )
    .bind(report)
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_ne!(reason.flatten().as_deref(), Some(ACTORLESS_LINEAGE));
    assert_eq!(
        settlement_row(&env.f, report).await.0,
        "rework_required",
        "the result was returned, not held"
    );
}

#[tokio::test]
async fn work_return_reworks_the_result_once_and_leaves_the_claim_to_the_replacement() {
    let env = auto_env("not_required", axum::http::StatusCode::OK).await;
    assert_eq!(
        send_back(&env, "delivery_unpublished").await,
        Settled::Returned
    );
    let row = settlement_row(&env.f, env.report.report_id).await;
    assert_eq!(
        (row.0.as_str(), row.1.as_deref()),
        ("rework_required", Some("delivery_unpublished"))
    );
    let evidence: Value =
        sqlx::query_scalar("SELECT evidence FROM profiled_auto_settlements WHERE report_id=$1")
            .bind(env.report.report_id)
            .fetch_one(&env.f.db.pool().await)
            .await
            .unwrap();
    assert_eq!(
        (&evidence["decided_by"], &evidence["decision"]),
        (&json!("playbook"), &json!("work.return"))
    );
    // No Graph write, and the claim stays until the replacement owner releases it.
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    assert!(env.holds_task().await);
    let mut db = env.f.db.pool().await.acquire().await.unwrap();
    let task = env.f.selection.lineage.task_id;
    assert!(
        !aq_profiled_state::replacement_sql::delivery_unpublished(&mut db, task)
            .await
            .unwrap(),
        "a playbook return does not trigger the legacy D1 hold"
    );

    // This fixture has a retained task ref and a quiescent effect ledger.
    let swept = settlement::reworked_without_facts(&env.f.state, None, 8).await;
    assert!(!swept.unwrap().contains(&env.report.report_id));
    // A replay answers the same; the result is no longer completed, and a
    // duplicate record of the report keeps the rework.
    assert_eq!(send_back(&env, "policy").await, Settled::Returned);
    assert_eq!(complete(&env).await, Settled::Stale);
    let auth = context(&env.f).await;
    results::record(&env.f.state, &auth, &env.report)
        .await
        .unwrap();
    let row = settlement_row(&env.f, env.report.report_id).await;
    assert_eq!(
        (row.0.as_str(), row.1.as_deref()),
        ("rework_required", Some("delivery_unpublished"))
    );
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
}

/// Plan R9: the server refused delivery's return of an owner-retried attempt's
/// result as `stale_result` (32 times from 2026-12-20 to 24), and each failed
/// check became a hold. It is returned, and counted against `max_returns`.
#[tokio::test]
async fn work_return_reworks_the_result_of_an_owner_retried_attempt() {
    use aq_playbook_domain::delivery_decisions as decisions;
    for reason in ["checks_failed", "merge_conflict"] {
        let env = auto_env("not_required", axum::http::StatusCode::OK).await;
        let pool = env.f.db.pool().await;
        let lineage = &env.f.selection.lineage;
        let (task, attempt) = (lineage.task_id, env.report.binding.attempt_id);
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        crate::common::retry::owner_retry_before(&mut tx, lineage.project_id, task, env.f.actor)
            .await;
        tx.commit().await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        assert!(
            aq_machine_control::owner_retry::single_start_lineage(&mut conn, task, attempt)
                .await
                .unwrap()
        );
        drop(conn);
        let port = aq_server::playbooks::host_adapters::ServerSettlement(env.f.state.clone());
        let input = json!({"reason": reason, "update_from_main": false});
        let answer = decisions::settle(
            &port,
            &pool,
            || Ok(NOW as i64),
            "work.return",
            &input,
            (task, env.report.report_id),
        );
        assert_eq!(answer.await.unwrap().outcome, "returned", "{reason}");
        let (decision, returns): (String, i32) = sqlx::query_as(
            "SELECT d.decision,t.returns FROM delivery_decisions d JOIN delivery_tasks t USING(task_id) WHERE d.result_id=$1",
        )
        .bind(env.report.report_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((decision.as_str(), returns), ("returned", 1));
    }
}

#[path = "playbook/enrollment.rs"]
mod enrollment;
#[path = "playbook/owner_retry.rs"]
mod owner_retry;
#[path = "playbook/recovery_lineage.rs"]
mod recovery_lineage;
#[path = "playbook/result_facts.rs"]
mod result_facts;
pub(super) use result_facts::work_reasons;

fn check_graph_completion(env: &AutoEnv) {
    let bodies = env.bodies.lock().unwrap();
    let operation = &bodies[0]["operations"][0];
    assert_eq!(operation["patch"], json!({"task_state":"completed"}));
    assert_eq!(operation["expected_version"], json!(env.expected_version));
    assert_eq!(
        bodies[0]["reason"],
        format!("Playbook accepted retained result {}", env.report.report_id)
    );
}

async fn check_stale_decision(env: &AutoEnv) {
    assert_eq!(complete(env).await, Settled::Stale);
    assert_eq!(send_back(env, "policy").await, Settled::Stale);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    assert!(env.holds_task().await);
}

async fn check_version_conflict(env: &AutoEnv) {
    let row = settlement_row(&env.f, env.report.report_id).await;
    assert_eq!(
        (row.0.as_str(), row.1.as_deref()),
        ("held", Some("graph_version_conflict"))
    );
}
#[path = "playbook/external_merge.rs"]
mod external_merge;
#[path = "playbook/not_deliverable.rs"]
mod not_deliverable;
#[path = "playbook/publication_recovery.rs"]
mod publication_recovery;

#[path = "playbook/return_harness.rs"]
mod return_harness;

/// 385fa29d / worker PR 261: approved evidence was merged while criteria
/// 1, 2 and 4 remained open. Publication must never imply Graph completion.
#[tokio::test]
async fn merged_evidence_only_result_is_retained_without_completing_the_task() {
    let body = r#"{"schema_version":1,"kind":"aq.default-completion.v1","delivery":"required","disposition":"evidence_only"}"#;
    let definition = aq_server::profiled_execution::definitions::Definition::new(
        artifact("default-completion-policy", body.as_bytes()),
        ArtifactKind::Definition,
        body.to_owned(),
    )
    .unwrap();
    let (f, _, mut report) = Box::pin(prepare_with_policy_checks(
        true,
        true,
        None,
        false,
        Some(definition),
        true,
    ))
    .await;
    report.conclusion =
        Label::new("Evidence-only integration result; criteria 1, 2 and 4 remain open.").unwrap();
    let env = finish_auto_env(
        f,
        report,
        axum::http::StatusCode::OK,
        ReportSource::Pushed { changed: true },
    )
    .await;
    record_merge(&env).await;
    let port = aq_server::playbooks::host_adapters::ServerSettlement(env.f.state.clone());
    let decision = aq_playbook_domain::delivery_decisions::settle_recorded_merge(
        &port,
        &env.f.db.pool().await,
        NOW as i64,
        (env.f.selection.lineage.task_id, env.report.report_id),
    )
    .await
    .unwrap();
    assert_eq!(decision.as_deref(), Some("evidence_only"));
    for _ in 0..2 {
        assert_eq!(complete(&env).await, Settled::EvidenceOnly);
        assert_eq!(env.writes.load(Ordering::SeqCst), 0);
        assert!(env.holds_task().await);
        let row = settlement_row(&env.f, env.report.report_id).await;
        assert_eq!(row.0, "evidence_only");
        let (evidence, operation, receipt): (Value, Option<Uuid>, Option<Value>) =
            sqlx::query_as("SELECT evidence,operation_id,receipt FROM profiled_auto_settlements WHERE report_id=$1")
                .bind(env.report.report_id).fetch_one(&env.f.db.pool().await).await.unwrap();
        assert_eq!(evidence["source_retained"], true);
        assert_eq!(
            evidence["publication"]["result_id"],
            json!(env.report.report_id)
        );
        let mut db = env.f.db.pool().await.acquire().await.unwrap();
        assert_eq!(
            aq_playbook_domain::delivery_decisions::decision(&mut db, env.report.report_id)
                .await
                .unwrap()
                .as_deref(),
            Some("evidence_only")
        );
        assert!(
            aq_playbook_domain::delivery_store::result_wait(&mut db, env.report.binding.attempt_id)
                .await
                .unwrap()
                .is_none(),
            "publication is settled"
        );
        assert!(operation.is_none());
        assert!(receipt.is_none());
        results::record(&env.f.state, &context(&env.f).await, &env.report)
            .await
            .unwrap();
    }
    assert_eq!(send_back(&env, "policy").await, Settled::Stale);
}
