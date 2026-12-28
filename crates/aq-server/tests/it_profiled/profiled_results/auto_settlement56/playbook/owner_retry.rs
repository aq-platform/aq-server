use super::super::replacement::seed_agent_binding;
use super::*;

pub(super) async fn held_retry_env(outcome: aq_admission::transport::ProcessOutcome) -> AutoEnv {
    held_env(outcome, ReportSource::Pushed { changed: true }).await
}

async fn held_env(
    outcome: aq_admission::transport::ProcessOutcome,
    source: ReportSource,
) -> AutoEnv {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../../../protocol/agent-access/v1/fixtures/mutation-delivery.json"
    ))
    .unwrap();
    let profile = fixture["proposal_profiles"][0]["profile"].clone();
    let (f, _, mut report) = Box::pin(prepare_with_policy_checks(
        true,
        true,
        Some(profile.clone()),
        false,
        Some(default_policy("not_required")),
        false,
    ))
    .await;
    report.outcome = outcome;
    let env = finish_auto_env(f, report, axum::http::StatusCode::OK, source).await;
    seed_agent_binding(&env, &profile).await;
    env
}

#[tokio::test]
async fn owner_retry_proves_the_pushed_source_and_effects_of_a_failed_policy_hold() {
    let env = Box::pin(held_retry_env(
        aq_admission::transport::ProcessOutcome::Failed,
    ))
    .await;
    let task = env.f.selection.lineage.task_id;
    let pool = env.f.db.pool().await;
    let facts = || async {
        sqlx::query_as::<_,(String,String)>("SELECT state#>>'{retention,kind}',state#>>'{effects,kind}' FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(env.report.binding.attempt_id).fetch_one(&pool).await.unwrap()
    };
    settlement::recover_held_for_retry(&env.f.state, task)
        .await
        .unwrap();
    assert_eq!(facts().await, ("pending".into(), "unknown".into()));
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','policy',$3)")
        .bind(env.report.report_id).bind(task).bind(NOW as i64).execute(&pool).await.unwrap();
    for _ in 0..2 {
        settlement::recover_held_for_retry(&env.f.state, task)
            .await
            .unwrap();
        assert_eq!(facts().await, ("retained".into(), "quiescent".into()));
    }
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    assert!(env.holds_task().await);
}

/// Self-repair P25: `task.retry` on a result delivery holds starts no agent.
/// It marks the hold so the next delivery pass announces the result again and
/// the delivery document decides from its current facts.
#[tokio::test]
async fn retry_of_a_held_result_reruns_delivery_and_starts_no_agent() {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let env = Box::pin(held_retry_env(
        aq_admission::transport::ProcessOutcome::Failed,
    ))
    .await;
    let task = env.f.selection.lineage.task_id;
    let project = env.f.selection.lineage.project_id;
    let pool = env.f.db.pool().await;
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,detail,decided_at_ms,facts_digest)
        VALUES($1,$2,'held','needs_input','The agent needs the API key name.',$3,'held-under')")
        .bind(env.report.report_id).bind(task).bind(NOW as i64).execute(&pool).await.unwrap();
    let attempts = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = attempts().await;
    let operation = Uuid::new_v4();
    let version = env.expected_version.to_string();
    let action = json!({"operation_id":operation,"kind":"task.retry",
        "subject":{"type":"task","id":task,"revision":version},"expected_versions":{"task":version},
        "payload":{"operation_id":operation,"project_id":project,"expected_version":version}});
    let response = aq_server::build_admin_router(env.f.state.clone())
        .oneshot(
            axum::http::Request::post("/api/v1/actions")
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(action.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert!(body.to_string().contains("delivery_rerun"), "{body}");
    let (decision, reason, digest, retried): (String, String, Option<String>, Option<i64>) =
        sqlx::query_as(
            "SELECT decision,reason,facts_digest,retried_at_ms FROM delivery_decisions WHERE result_id=$1",
        )
        .bind(env.report.report_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        (decision.as_str(), reason.as_str(), digest.as_deref()),
        ("held", "needs_input", Some("")),
        "held until delivery decides again"
    );
    // Task d5ee42e1: the rerun records the retry, so that a check wait of the
    // rerun merges current main under checks that failed before main moved.
    assert!(retried.is_some_and(|at| at > 0), "{retried:?}");
    assert_eq!(attempts().await, before, "no agent starts");
    assert!(env.holds_task().await);
}

#[tokio::test]
async fn graph_conflict_reconciles_and_the_original_owner_retry_can_replace_it() {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let env = Box::pin(held_env(
        aq_admission::transport::ProcessOutcome::Success,
        ReportSource::Pushed { changed: false },
    ))
    .await;
    let h = RetryHistory::of(env).await;
    let env = &h.env;
    let before: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(h.attempt)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    env.recovery.write_status.store(409, Ordering::SeqCst);
    assert_eq!(complete(env).await, Settled::Stale);
    check_version_conflict(env).await;
    let facts = settlement::record_replacement_facts(&env.f.state, h.result)
        .await
        .unwrap();
    assert!(facts.source_retained && facts.effects_quiescent);
    assert!(
        !facts.changed,
        "dispatch already reconciled the stopped attempt"
    );
    assert!(
        env.holds_task().await,
        "reconciliation alone never releases it"
    );
    // A deployed predecessor may already be held without either fact. The
    // backfill sweep and owner retry must find that exact current report too.
    sqlx::query("UPDATE profiled_authority_hot SET state=$2 WHERE attempt_id=$1")
        .bind(h.attempt)
        .bind(before)
        .execute(&h.pool)
        .await
        .unwrap();
    assert!(
        settlement::reworked_without_facts(&env.f.state, None, 8)
            .await
            .unwrap()
            .contains(&h.result)
    );
    settlement::recover_held_for_retry(&env.f.state, h.task)
        .await
        .unwrap();
    assert!(
        !settlement::reworked_without_facts(&env.f.state, None, 8)
            .await
            .unwrap()
            .contains(&h.result)
    );
    super::super::replacement::seed_native_offer_clock(&h.pool, h.attempt).await;
    let project = env.f.selection.lineage.project_id;
    h.seed_pinned_export(project).await;
    let operation = Uuid::new_v4();
    let version = env.expected_version.to_string();
    let action = json!({"operation_id":operation,"kind":"task.retry",
        "subject":{"type":"task","id":h.task,"revision":version},"expected_versions":{"task":version},
        "payload":{"operation_id":operation,"project_id":project,"expected_version":version}});
    let response = aq_server::build_admin_router(env.f.state.clone())
        .oneshot(
            axum::http::Request::post("/api/v1/actions")
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(action.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert!(!env.holds_task().await);
    assert_eq!(
        env.writes.load(Ordering::SeqCst),
        1,
        "no stale Graph replay"
    );
}

#[tokio::test]
async fn owner_retry_of_conflict_and_exhausted_lineage_releases_retained_source() {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let h = RetryHistory::new().await;
    let project = h.env.f.selection.lineage.project_id;
    super::super::replacement::seed_native_offer_clock(&h.pool, h.attempt).await;
    h.seed_pinned_export(project).await;
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','policy',$3)")
        .bind(h.result).bind(h.task).bind(NOW as i64).execute(&h.pool).await.unwrap();
    sqlx::query("INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at) VALUES($1,$2,1,$3,'lineage_retry_budget_exhausted',$4,'held for owner',now())")
        .bind(Uuid::new_v4()).bind(h.task).bind(project).bind(h.attempt).execute(&h.pool).await.unwrap();
    h.record("pull_request.await_checks", "conflict", h.result)
        .await;
    assert!(h.env.holds_task().await);
    let operation = Uuid::new_v4();
    let version = h.env.expected_version.to_string();
    let action = json!({"operation_id":operation,"kind":"task.retry","reason":"Repair the retained branch conflict",
        "subject":{"type":"task","id":h.task,"revision":version},"expected_versions":{"task":version},
        "payload":{"operation_id":operation,"project_id":project,"expected_version":version}});
    let response = aq_server::build_admin_router(h.env.f.state.clone())
        .oneshot(
            axum::http::Request::post("/api/v1/actions")
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(action.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert!(body.to_string().contains("replacement_release"), "{body}");
    assert!(!body.to_string().contains("delivery_rerun"), "{body}");
    assert!(!h.env.holds_task().await);
    let retained: String = sqlx::query_scalar(
        "SELECT state#>>'{retention,kind}' FROM profiled_authority_hot WHERE attempt_id=$1",
    )
    .bind(h.attempt)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(retained, "retained");
    let pushed = aq_delivery::git_grant::pushed_of(&h.pool, h.result)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pushed.head, "4".repeat(40));
    assert_ne!(pushed.head, h.env.f.profiled.source.base.hex);
    let mut fact = serde_json::to_value(pushed).unwrap();
    fact.sort_all_objects();
    let digest = aq_admission::Digest::of(&serde_json::to_vec(&fact).unwrap());
    let released_digest: String = sqlx::query_scalar(
        "SELECT retained_source_receipt_digest FROM profiled_replacement_releases WHERE attempt_id=$1"
    ).bind(h.attempt).fetch_one(&h.pool).await.unwrap();
    assert_eq!(
        released_digest,
        digest.as_str(),
        "release pins the retained task head, not the original base"
    );
}

struct RetryHistory {
    env: AutoEnv,
    pool: sqlx::PgPool,
    task: Uuid,
    attempt: Uuid,
    result: Uuid,
    namespace: Uuid,
}
impl RetryHistory {
    async fn new() -> Self {
        let env = Box::pin(held_retry_env(
            aq_admission::transport::ProcessOutcome::Success,
        ))
        .await;
        Self::of(env).await
    }
    async fn of(env: AutoEnv) -> Self {
        let pool = env.f.db.pool().await;
        let lineage = &env.f.selection.lineage;
        let (task, attempt, result) = (
            lineage.task_id,
            env.report.binding.attempt_id,
            env.report.report_id,
        );
        let ns = Uuid::new_v4();
        sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest) VALUES($1,1,'retry',$2,$3,$4,repeat('a',64),repeat('b',64))")
        .bind(ns).bind(lineage.workspace_id).bind(lineage.project_id).bind(env.f.actor).execute(&pool).await.unwrap();
        Self {
            env,
            pool,
            task,
            attempt,
            result,
            namespace: ns,
        }
    }
    async fn seed_pinned_export(&self, project: Uuid) {
        // The normal offer fence also requires a source export linked to the
        // predecessor's pinned binding. This fixture otherwise seeds result custody only.
        let export = Uuid::new_v4();
        let mut tx = self.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO profiled_source_exports(operation_id,project_id,request_bytes,request_digest,reserved_bytes,charged_bytes,state)
         SELECT $1,project_id,v,encode(sha256(v),'hex'),1048577,1048577,'pending'
         FROM project_execution_bindings, LATERAL (SELECT convert_to(jsonb_build_object('project_revision',revision)::text,'UTF8') v) pinned
         WHERE project_id=$2").bind(export).bind(project).execute(&mut *tx).await.unwrap();
        sqlx::query(
            "INSERT INTO profiled_launch_source_exports(attempt_id,operation_id) VALUES($1,$2)",
        )
        .bind(self.attempt)
        .bind(export)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    async fn record(&self, command: &str, status: &str, report: Uuid) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms) VALUES($1,$2,1,$3,$4,$5,0,$6,$7,CASE WHEN $7='running' THEN NULL ELSE '{}'::jsonb END,$8)")
            .bind(id).bind(self.namespace).bind(id.to_string()).bind(command).bind(self.task.to_string())
            .bind(json!({"result_ready":{"result_id":report,"attempt_id":self.attempt},"result_head":"4".repeat(40),"pull_request":228}))
            .bind(status).bind(NOW as i64).execute(&self.pool).await.unwrap();
        id
    }
    async fn check_running_pr(&self) {
        let result = self.result;
        let check = self
            .record("pull_request.await_checks", "running", result)
            .await;
        let reasons = work_reasons(&self.env).await;
        assert!(reasons.iter().any(|r| {
            r["code"] == "result_ready_no_delivery_policy"
                && r["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("PR #228") && m.contains(&"4".repeat(40)))
        }));
        sqlx::query("UPDATE playbook_host_operations SET status='passed',output='{}',completed_at_ms=$2 WHERE operation_id=$1")
        .bind(check).bind(NOW as i64).execute(&self.pool).await.unwrap();
        assert!(
            !work_reasons(&self.env)
                .await
                .iter()
                .any(|r| r["message"].as_str().is_some_and(|m| m.contains("PR #228")))
        );
    }
    fn notification(
        &self,
    ) -> (
        aq_playbook_domain::delivery_store::PgDelivery,
        aq_playbook_domain::host10::ResultReady,
        Value,
    ) {
        let port = aq_playbook_domain::delivery_store::PgDelivery(self.pool.clone());
        let origin = aq_playbook_domain::host10::ResultReady {
            task_id: self.task,
            result_id: self.result,
            project_id: self.env.f.selection.lineage.project_id,
            attempt_id: self.attempt,
            version: 1,
        };
        let notice = json!({"text":"Inspect this held result."});
        (port, origin, notice)
    }
    async fn check_behind_base(&self) {
        let task = self.task;
        let result = self.result;
        let lineage = &self.env.f.selection.lineage;
        sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','returns_exhausted',$3)")
        .bind(result).bind(task).bind(NOW as i64).execute(&self.pool).await.unwrap();
        self.record("pull_request.await_checks", "conflict", Uuid::new_v4())
            .await;
        assert_eq!(
            aq_delivery::git_grant::held_report(&self.pool, self.task)
                .await
                .unwrap(),
            None
        );
        let behind = self
            .record("pull_request.await_checks", "conflict", result)
            .await;
        sqlx::query("UPDATE playbook_host_operations SET request=request || '{\"answer_note\":\"behind_base\"}'::jsonb WHERE operation_id=$1")
        .bind(behind).execute(&self.pool).await.unwrap();
        let reasons = work_reasons(&self.env).await;
        assert!(
            reasons
                .iter()
                .any(|r| r["message"].as_str().is_some_and(|text| text
                    .contains("pull_request.await_checks")
                    && text.contains("behind its base")
                    && text.contains("qualifies for repair")
                    && text.contains(&"4".repeat(40))))
        );
        let (port, origin, notice) = self.notification();
        let mut tx = self.pool.begin().await.unwrap();
        let (_, body) = aq_playbook_domain::delivery_decisions::notification(
            &mut tx,
            &port,
            Some(origin),
            lineage.project_id,
            &notice,
        )
        .await
        .unwrap();
        assert!(body.contains("behind its base") && body.contains("qualifies for repair"));
        assert!(
            aq_playbook_domain::delivery_decisions::notification(
                &mut tx,
                &port,
                Some(origin),
                Uuid::new_v4(),
                &notice,
            )
            .await
            .is_err()
        );
        tx.rollback().await.unwrap();
    }
    async fn failed_log(&self, head: String, log: String) {
        sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,checks_failed,checks_log_head,checks_log_tail,updated_at_ms) VALUES($1,228,'https://example.test/pr/228','open','mergeable','failed','[\"unit\"]',$2,$3,$4) ON CONFLICT(task_id) DO UPDATE SET checks_log_head=$2,checks_log_tail=$3")
                .bind(self.task).bind(head).bind(log).bind(NOW as i64)
                .execute(&self.pool).await.unwrap();
    }
    async fn check_failed_log(&self) {
        let task = self.task;
        let result = self.result;
        let lineage = &self.env.f.selection.lineage;
        // A failed required check also carries the redacted tail of its job
        // log, for the exact head it was read at (spec 0021 section 5.3).
        let failed = self
            .record("pull_request.await_checks", "failed", result)
            .await;
        sqlx::query("UPDATE playbook_host_operations SET completed_at_ms=$2 WHERE operation_id=$1")
            .bind(failed)
            .bind(NOW as i64 + 1)
            .execute(&self.pool)
            .await
            .unwrap();
        let log: String = (0..2000)
            .map(|i| format!("== unit ==\nline {i:04} of the failed job\n"))
            .chain(["FAILED test_flaky\n".to_owned()])
            .collect();
        self.failed_log("4".repeat(40), log.clone()).await;
        let shown = |reasons: &[Value]| {
            reasons.iter().any(|r| {
                r["message"].as_str().is_some_and(|m| {
                    m.contains("recorded failed from pull_request.await_checks")
                        && m.contains("untrusted")
                        && m.contains("FAILED test_flaky")
                        // Cut to the message limit, so the Work view stays in its contract.
                        && m.len() <= aq_playbook_domain::delivery_store::SUPERVISOR_MESSAGE_BYTES
                })
            })
        };
        assert!(
            shown(&work_reasons(&self.env).await),
            "task.work shows the tail"
        );
        let (port, origin, notice) = self.notification();
        let mut tx = self.pool.begin().await.unwrap();
        let (_, body) = aq_playbook_domain::delivery_decisions::notification(
            &mut tx,
            &port,
            Some(origin),
            lineage.project_id,
            &notice,
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        assert!(
            body.contains("FAILED test_flaky"),
            "the notice shows the tail"
        );
        assert!(
            body.len() <= aq_playbook_domain::delivery_store::SUPERVISOR_MESSAGE_BYTES,
            "a long tail is cut to fit the notice, not the notice dropped: {}",
            body.len()
        );
        assert!(
            body.contains(aq_playbook_domain::hold_notice::COMMANDS),
            "the instructions stay"
        );
        // A tail read for another head is not this result's.
        self.failed_log("5".repeat(40), log).await;
        assert!(!shown(&work_reasons(&self.env).await));
        sqlx::query("DELETE FROM delivery_pull_requests WHERE task_id=$1")
            .bind(task)
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM playbook_host_operations WHERE operation_id=$1")
            .bind(failed)
            .execute(&self.pool)
            .await
            .unwrap();
    }
    async fn check_merge_conflict(&self) {
        let task = self.task;
        let attempt = self.attempt;
        let result = self.result;
        let merge = self.record("pull_request.merge", "running", result).await;
        assert_eq!(
            aq_delivery::git_grant::held_report(&self.pool, self.task)
                .await
                .unwrap(),
            None
        );
        assert!(!work_reasons(&self.env).await.iter().any(|r| {
            r["message"]
                .as_str()
                .is_some_and(|s| s.contains("qualifies for repair"))
        }));
        sqlx::query("UPDATE playbook_host_operations SET status='conflict',output='{}',completed_at_ms=$2 WHERE operation_id=$1")
        .bind(merge).bind(NOW as i64).execute(&self.pool).await.unwrap();
        assert_eq!(
            aq_delivery::git_grant::held_report(&self.pool, self.task)
                .await
                .unwrap(),
            Some(result)
        );
        settlement::recover_held_for_retry(&self.env.f.state, task)
            .await
            .unwrap();
        let facts: (String,String)=sqlx::query_as("SELECT state#>>'{retention,kind}',state#>>'{effects,kind}' FROM profiled_authority_hot WHERE attempt_id=$1")
        .bind(attempt).fetch_one(&self.pool).await.unwrap();
        assert_eq!(facts, ("retained".into(), "quiescent".into()));
        assert!(self.env.holds_task().await);
        assert_eq!(self.env.writes.load(Ordering::SeqCst), 0);
    }
    async fn check_returned_budget_hold(&self) {
        let task = self.task;
        let attempt = self.attempt;
        let result = self.result;
        let lineage = &self.env.f.selection.lineage;
        // A return followed by a budget hold also carries the original PR
        // evidence, allowing a supervisor to compare independently recorded heads.
        sqlx::query("UPDATE delivery_decisions SET decision='returned',reason='merge_conflict',update_from_main=true WHERE result_id=$1")
        .bind(result).execute(&self.pool).await.unwrap();
        sqlx::query("UPDATE supervisor_controls c SET enabled=true,profile='{}',approved_by=$2 FROM supervisor_conversation_ids i WHERE i.conversation_id=c.conversation_id AND i.project_id=$1")
        .bind(lineage.project_id).bind(self.env.f.actor).execute(&self.pool).await.unwrap();
        sqlx::query("INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at) VALUES($1,$2,1,$3,'lineage_cost_budget_exhausted',$4,'returned',to_timestamp($5))")
        .bind(Uuid::new_v4()).bind(task).bind(lineage.project_id).bind(attempt).bind(NOW as f64 / 1000.0).execute(&self.pool).await.unwrap();
        let reasons = work_reasons(&self.env).await;
        let evidence = format!("returned result {result}. Worker outcome: success.");
        assert!(reasons.iter().any(|r| {
            r["blocker_owner"] == "project_owner"
                && r["wake_condition"] == "owner_retry_authorized"
                && r["message"]
                    .as_str()
                    .is_some_and(|text| text.contains(&evidence) && text.contains(&"4".repeat(40)))
        }));
        assert!(
            aq_playbook_domain::delivery_store::returned_result_evidence(
                &mut self.pool.acquire().await.unwrap(),
                Uuid::new_v4(),
                task,
                attempt
            )
            .await
            .unwrap()
            .is_none()
        );
        sqlx::query("UPDATE delivery_decisions SET reason='checks_failed',detail='tests (shard 3/6)',update_from_main=false WHERE result_id=$1")
        .bind(result).execute(&self.pool).await.unwrap();
        assert!(work_reasons(&self.env).await.iter().any(|r| {
            r["message"]
                .as_str()
                .is_some_and(|m| m.contains("tests (shard 3/6)"))
        }));
    }
}

#[tokio::test]
async fn liveness_owner_retry_reconciles_a_stopped_cancellation_with_a_pushed_failure() {
    use aq_delivery::git_grant::cancelled_retry_report;
    use aq_server::profiled_execution::{cancellation, replacement};

    let env = Box::pin(held_retry_env(
        aq_admission::transport::ProcessOutcome::Failed,
    ))
    .await;
    let task = env.f.selection.lineage.task_id;
    let attempt = env.report.binding.attempt_id;
    let pool = env.f.db.pool().await;
    super::super::replacement::seed_native_offer_clock(&pool, attempt).await;
    assert_eq!(cancelled_retry_report(&pool, task).await.unwrap(), None);
    let cancelled = cancellation::cancel(
        &env.f.state,
        attempt,
        Uuid::new_v4(),
        "Stop after the stored credential expired",
    )
    .await
    .unwrap();
    assert!(matches!(
        cancelled.disposition,
        cancellation::Disposition::Requested
    ));
    assert_eq!(
        cancelled_retry_report(&pool, task).await.unwrap(),
        Some(env.report.report_id)
    );
    assert_eq!(send_back(&env, "policy").await, Settled::Stale);
    assert_eq!(
        replacement::assess_task(&env.f.state, task, NOW + 1)
            .await
            .unwrap(),
        replacement::Assessment::Blocked("replacement_effects_unreconciled")
    );
    for _ in 0..2 {
        settlement::recover_held_for_retry(&env.f.state, task)
            .await
            .unwrap();
    }
    let facts: (String, String) = sqlx::query_as(
        "SELECT state#>>'{retention,kind}',state#>>'{effects,kind}'
         FROM profiled_authority_hot WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(facts, ("retained".into(), "quiescent".into()));
    assert!(matches!(
        replacement::assess_task(&env.f.state, task, NOW + 1)
            .await
            .unwrap(),
        replacement::Assessment::Replace(_)
    ));
    assert!(env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn exhausted_success_retry_requires_a_final_pr_failure_for_this_exact_result() {
    let history = RetryHistory::new().await;
    history.check_running_pr().await;
    history.check_behind_base().await;
    history.check_failed_log().await;
    history.check_merge_conflict().await;
    history.check_returned_budget_hold().await;
}

/// Keep work moving (2026-11-24): the periodic sweep proves the stopped attempt of a result the
/// delivery playbook held at its return limit, without a retry. The proof alone releases
/// nothing: the held result is replaced only after an override recorded since the hold, and
/// never while one of its delivery operations is still running. The override starts the return
/// count again.
#[tokio::test]
async fn the_sweep_reconciles_a_held_result_and_only_an_override_lets_it_be_replaced() {
    use aq_server::profiled_execution::{
        expiry::ReworkSweep,
        replacement::{self, Assessment},
    };
    let env = Box::pin(held_retry_env(
        aq_admission::transport::ProcessOutcome::Failed,
    ))
    .await;
    let (task, attempt, result) = (
        env.f.selection.lineage.task_id,
        env.report.binding.attempt_id,
        env.report.report_id,
    );
    let pool = env.f.db.pool().await;
    super::super::replacement::seed_native_offer_clock(&pool, attempt).await;
    let facts = || async {
        sqlx::query_as::<_,(String,String)>("SELECT state#>>'{retention,kind}',state#>>'{effects,kind}' FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(attempt).fetch_one(&pool).await.unwrap()
    };
    let returns = || async {
        sqlx::query_scalar::<_, i32>("SELECT returns FROM delivery_tasks WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let assess = || replacement::assess_task(&env.f.state, task, NOW + 1);
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','returns_exhausted',$3)")
        .bind(result).bind(task).bind(NOW as i64).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO delivery_tasks(task_id,returns) VALUES($1,3)")
        .bind(task)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(facts().await, ("pending".into(), "unknown".into()));
    for _ in 0..2 {
        ReworkSweep::default().tick(&env.f.state).await.unwrap();
        assert_eq!(facts().await, ("retained".into(), "quiescent".into()));
        assert_eq!(
            assess().await.unwrap(),
            Assessment::Blocked("returns_exhausted")
        );
    }
    assert!(env.holds_task().await, "the sweep releases nothing");
    // A delivery operation for the result that is still running blocks even an override.
    let namespace = Uuid::new_v4();
    let lineage = &env.f.selection.lineage;
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest) VALUES($1,1,'gate',$2,$3,$4,repeat('a',64),repeat('b',64))")
        .bind(namespace).bind(lineage.workspace_id).bind(lineage.project_id).bind(env.f.actor).execute(&pool).await.unwrap();
    let merge = Uuid::new_v4();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,created_at_ms) VALUES($1,$2,1,$3,'pull_request.merge',$4,0,$5,'running',$6)")
        .bind(merge).bind(namespace).bind(merge.to_string()).bind(task.to_string())
        .bind(json!({"result_ready":{"result_id":result,"attempt_id":attempt}}))
        .bind(NOW as i64).execute(&pool).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let o = aq_machine_control::holds::Override {
        operation_id: Uuid::new_v4(),
        attempt_id: attempt,
        hold_code: "returns_exhausted".into(),
        reason: "The shared test database is now provisioned".into(),
        actor: "owner@localhost".into(),
        recorded_at_ms: NOW as i64 + 1,
        spent_microunits: None,
    };
    aq_machine_control::holds::record_override(&mut conn, task, &o, chrono::Utc::now())
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        returns().await,
        0,
        "the override starts the return count again"
    );
    assert_eq!(
        assess().await.unwrap(),
        Assessment::Blocked("replacement_delivery_effects_pending")
    );
    sqlx::query("UPDATE playbook_host_operations SET status='conflict',output='{}',completed_at_ms=$2 WHERE operation_id=$1")
        .bind(merge).bind(NOW as i64).execute(&pool).await.unwrap();
    let Assessment::Replace(r) = assess().await.unwrap() else {
        panic!("an overridden, quiescent held result is replaceable");
    };
    assert_eq!((r.predecessor, r.needs_release), (attempt, true));
    assert!(env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
}

/// A successful result the delivery policy held (here: no changes) is reconciled like a failed
/// one: the sweep proves its pushed source and quiescent effects, so an owner override can
/// replace it. Before, `held_report` ignored it and an approved retry waited forever on
/// `replacement_effects_unreconciled`. A merge that may have landed still excludes it.
#[tokio::test]
async fn the_sweep_reconciles_a_successful_result_held_by_policy() {
    use aq_server::profiled_execution::{
        expiry::ReworkSweep,
        replacement::{self, Assessment},
    };
    let history = RetryHistory::new().await;
    let (pool, task, attempt, result) =
        (&history.pool, history.task, history.attempt, history.result);
    super::super::replacement::seed_native_offer_clock(pool, attempt).await;
    let facts = || async {
        sqlx::query_as::<_,(String,String)>("SELECT state#>>'{retention,kind}',state#>>'{effects,kind}' FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(attempt).fetch_one(pool).await.unwrap()
    };
    let assess = || replacement::assess_task(&history.env.f.state, task, NOW + 1);
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','policy',$3)")
        .bind(result).bind(task).bind(NOW as i64).execute(pool).await.unwrap();
    let merge = history
        .record("pull_request.merge", "running", result)
        .await;
    ReworkSweep::default()
        .tick(&history.env.f.state)
        .await
        .unwrap();
    assert_eq!(facts().await, ("pending".into(), "unknown".into()));
    sqlx::query("UPDATE playbook_host_operations SET status='refused',output='{}',completed_at_ms=$2 WHERE operation_id=$1")
        .bind(merge).bind(NOW as i64).execute(pool).await.unwrap();
    ReworkSweep::default()
        .tick(&history.env.f.state)
        .await
        .unwrap();
    assert_eq!(facts().await, ("retained".into(), "quiescent".into()));
    assert_eq!(
        assess().await.unwrap(),
        Assessment::Blocked("delivery_policy_held")
    );
    let o = aq_machine_control::holds::Override {
        operation_id: Uuid::new_v4(),
        attempt_id: attempt,
        hold_code: "delivery_policy_held".into(),
        reason: "The probe passed; run it again".into(),
        actor: "owner@localhost".into(),
        recorded_at_ms: NOW as i64 + 1,
        spent_microunits: None,
    };
    let mut conn = pool.acquire().await.unwrap();
    aq_machine_control::holds::record_override(&mut conn, task, &o, chrono::Utc::now())
        .await
        .unwrap();
    drop(conn);
    let Assessment::Replace(r) = assess().await.unwrap() else {
        panic!("an overridden, reconciled policy hold is replaceable");
    };
    assert_eq!((r.predecessor, r.needs_release), (attempt, true));
    assert!(history.env.holds_task().await);
    assert_eq!(history.env.writes.load(Ordering::SeqCst), 0);
}

/// Live 2026-11-29: an owner retry of a successful result held `not_mergeable` waited forever on
/// `replacement_effects_unreconciled`, since `held_report` never took that hold (its PR may have
/// merged outside delivery, as #347 had). Once delivery's probe has seen the PR open and unmerged
/// since the hold, the retry reconciles the attempt and the owner's override replaces it.
#[tokio::test]
async fn a_retry_of_a_not_mergeable_hold_proceeds_once_its_pr_is_seen_unmerged() {
    use aq_server::profiled_execution::replacement::{self, Assessment};
    let history = RetryHistory::new().await;
    let (pool, task, attempt, result) =
        (&history.pool, history.task, history.attempt, history.result);
    super::super::replacement::seed_native_offer_clock(pool, attempt).await;
    let facts = || async {
        sqlx::query_as::<_,(String,String)>("SELECT state#>>'{retention,kind}',state#>>'{effects,kind}' FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(attempt).fetch_one(pool).await.unwrap()
    };
    let assess = || replacement::assess_task(&history.env.f.state, task, NOW + 1);
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','not_mergeable',$3)")
        .bind(result).bind(task).bind(NOW as i64).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,checks_failed,updated_at_ms) VALUES($1,228,'https://example.test/pr/228','open','unknown','passed','[]',$2)")
        .bind(task).bind(NOW as i64 - 1).execute(pool).await.unwrap();
    history
        .record("pull_request.merge", "refused", result)
        .await;
    settlement::recover_held_for_retry(&history.env.f.state, task)
        .await
        .unwrap();
    assert_eq!(facts().await, ("pending".into(), "unknown".into()));
    assert_eq!(
        assess().await.unwrap(),
        Assessment::Blocked("replacement_effects_unreconciled"),
        "a PR last seen before the hold may have merged since"
    );
    // Delivery's probe of the hold saw the PR open and unmerged.
    sqlx::query("UPDATE delivery_pull_requests SET updated_at_ms=$2 WHERE task_id=$1")
        .bind(task)
        .bind(NOW as i64 + 1)
        .execute(pool)
        .await
        .unwrap();
    settlement::recover_held_for_retry(&history.env.f.state, task)
        .await
        .unwrap();
    assert_eq!(facts().await, ("retained".into(), "quiescent".into()));
    assert_eq!(
        assess().await.unwrap(),
        Assessment::Blocked("delivery_policy_held")
    );
    let o = aq_machine_control::holds::Override {
        operation_id: Uuid::new_v4(),
        attempt_id: attempt,
        hold_code: "delivery_policy_held".into(),
        reason: "Retry the unmerged result".into(),
        actor: "owner@localhost".into(),
        recorded_at_ms: NOW as i64 + 2,
        spent_microunits: None,
    };
    let mut conn = pool.acquire().await.unwrap();
    aq_machine_control::holds::record_override(&mut conn, task, &o, chrono::Utc::now())
        .await
        .unwrap();
    drop(conn);
    let Assessment::Replace(r) = assess().await.unwrap() else {
        panic!("an overridden, reconciled not_mergeable hold is replaceable");
    };
    assert_eq!((r.predecessor, r.needs_release), (attempt, true));
    assert_eq!(history.env.writes.load(Ordering::SeqCst), 0);
}

/// A successful no-change result the delivery judge refused until its returns ran out is
/// reconciled like a policy hold: nothing was published, so its source is the pushed base and
/// its effects are quiescent. Before, `held_report` took a `returns_exhausted` success only
/// with a failed PR, and the owner's approved retry waited forever on its effects.
#[tokio::test]
async fn the_sweep_reconciles_a_judged_no_change_result_whose_returns_ran_out() {
    use aq_server::profiled_execution::{
        expiry::ReworkSweep,
        replacement::{self, Assessment},
    };
    let env = Box::pin(held_env(
        aq_admission::transport::ProcessOutcome::Success,
        ReportSource::Pushed { changed: false },
    ))
    .await;
    let history = RetryHistory::of(env).await;
    let (pool, task, attempt, result) =
        (&history.pool, history.task, history.attempt, history.result);
    super::super::replacement::seed_native_offer_clock(pool, attempt).await;
    let facts = || async {
        sqlx::query_as::<_,(String,String)>("SELECT state#>>'{retention,kind}',state#>>'{effects,kind}' FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(attempt).fetch_one(pool).await.unwrap()
    };
    let assess = || replacement::assess_task(&history.env.f.state, task, NOW + 1);
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','returns_exhausted',$3)")
        .bind(result).bind(task).bind(NOW as i64).execute(pool).await.unwrap();
    // A published branch for the result is an effect this rule does not reconcile.
    let publish = history.record("branch.publish", "published", result).await;
    ReworkSweep::default()
        .tick(&history.env.f.state)
        .await
        .unwrap();
    assert_eq!(facts().await, ("pending".into(), "unknown".into()));
    sqlx::query("DELETE FROM playbook_host_operations WHERE operation_id=$1")
        .bind(publish)
        .execute(pool)
        .await
        .unwrap();
    ReworkSweep::default()
        .tick(&history.env.f.state)
        .await
        .unwrap();
    assert_eq!(facts().await, ("retained".into(), "quiescent".into()));
    assert_eq!(
        assess().await.unwrap(),
        Assessment::Blocked("returns_exhausted")
    );
    let o = aq_machine_control::holds::Override {
        operation_id: Uuid::new_v4(),
        attempt_id: attempt,
        hold_code: "returns_exhausted".into(),
        reason: "The judge now checks agent-side criteria only".into(),
        actor: "owner@localhost".into(),
        recorded_at_ms: NOW as i64 + 1,
        spent_microunits: None,
    };
    let mut conn = pool.acquire().await.unwrap();
    aq_machine_control::holds::record_override(&mut conn, task, &o, chrono::Utc::now())
        .await
        .unwrap();
    drop(conn);
    let Assessment::Replace(r) = assess().await.unwrap() else {
        panic!("an overridden, reconciled no-change result is replaceable");
    };
    assert_eq!((r.predecessor, r.needs_release), (attempt, true));
    assert!(history.env.holds_task().await);
    assert_eq!(history.env.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn retry_reconciles_terminal_publication_refusal_after_restart() {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let h = RetryHistory::new().await;
    let env = &h.env;
    let task = h.task;
    let report = h.result;
    let attempt = h.attempt;
    super::super::replacement::seed_native_offer_clock(&h.pool, attempt).await;
    let project = env.f.selection.lineage.project_id;
    h.seed_pinned_export(project).await;
    let version = env.expected_version.to_string();
    let original = Uuid::new_v4();
    let publication = Uuid::new_v4();
    let head = "4".repeat(40);
    let provenance = json!({"result_ready":{"task_id":task,"project_id":project,"attempt_id":attempt,"result_id":report},"result_head":head});
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms) VALUES($1,$2,1,$3,'branch.publish',$4,0,$5,'refused','{\"reason\":\"unreachable\"}',$6,$6)")
        .bind(publication).bind(h.namespace).bind(publication.to_string())
        .bind(task.to_string()).bind(&provenance).bind(NOW as i64).execute(&h.pool).await.unwrap();
    // An earlier refusal, from a destination aq-git held, does not hide the later rejection.
    let held = Uuid::new_v4();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms) VALUES($1,$2,1,$3,'branch.publish',$4,0,$5 || '{\"answer_note\":\"publication_indeterminate\"}'::jsonb,'refused','{\"reason\":\"unreachable\"}',$6,$6)")
        .bind(held).bind(h.namespace).bind(held.to_string())
        .bind(task.to_string()).bind(&provenance).bind(NOW as i64 - 1).execute(&h.pool).await.unwrap();

    let query = json!({"operation_id":original,"kind":"task.retry",
        "subject":{"type":"task","id":task,"revision":version},"expected_versions":{"task":version},
        "payload":{"operation_id":original,"project_id":project,"expected_version":version}});
    let response = aq_server::build_admin_router(env.f.state.clone())
        .oneshot(
            axum::http::Request::post("/api/v1/actions")
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(query.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["disposition"], "pending", "{body}");
    assert!(
        env.holds_task().await,
        "unreachable alone may have dispatched"
    );

    // The persisted authorisation survives process restart. AQ Git later gives
    // an explicit remote rejection for this exact report and retained head.
    sqlx::query("UPDATE playbook_host_operations SET request=request || '{\"answer_note\":\"remote_rejected\"}'::jsonb WHERE operation_id=$1")
        .bind(publication).execute(&h.pool).await.unwrap();
    let schedule = || {
        sqlx::query("UPDATE owner_task_retry_intents SET next_check_at=to_timestamp(1) WHERE operation_id=$1")
        .bind(original).execute(&h.pool)
    };
    sqlx::raw_sql(
        "CREATE FUNCTION delay_owner_release() RETURNS trigger LANGUAGE plpgsql AS $$
      BEGIN RAISE EXCEPTION 'fixture interrupted owner release'; END $$;
      CREATE TRIGGER delay_owner_release BEFORE INSERT ON profiled_replacement_releases
      FOR EACH ROW EXECUTE FUNCTION delay_owner_release();",
    )
    .execute(&h.pool)
    .await
    .unwrap();
    schedule().await.unwrap();
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let sweep = tokio::spawn(aq_server::profiled_execution::expiry::run(
        env.f.state.clone(),
        shutdown,
    ));
    tokio::time::timeout(std::time::Duration::from_secs(12), async {
        while !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM profiled_auto_settlements WHERE report_id=$1 AND reason='branch_publication_rejected')")
            .bind(report).fetch_one(&h.pool).await.unwrap() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }).await.expect("the original approval retains its publication proof");
    use aq_playbook_domain::delivery_store::DeliveryPort;
    let (port, origin, _) = h.notification();
    let mut tx = h.pool.begin().await.unwrap();
    assert!(
        !port.lock_current(&mut tx, &origin).await.unwrap(),
        "new or resumed delivery effects are fenced before release"
    );
    tx.rollback().await.unwrap();
    use aq_server::profiled_execution::replacement;
    let assessment = replacement::assess_task(&env.f.state, task, NOW + 1)
        .await
        .unwrap();
    let replacement = assessment
        .replacement()
        .expect("proofs now allow the owner to release");
    assert!(matches!(
        replacement::release(&env.f.state, task, replacement).await,
        Err(aq_server::error::AppError::Conflict(_))
    ));
    sqlx::query("DROP TRIGGER delay_owner_release ON profiled_replacement_releases")
        .execute(&h.pool)
        .await
        .unwrap();
    schedule().await.unwrap();
    let check = tokio::time::timeout(std::time::Duration::from_secs(12), async {
        loop {
            let disposition: String = sqlx::query_scalar(
                "SELECT disposition FROM dashboard_operations WHERE operation_id=$1",
            )
            .bind(original)
            .fetch_one(&h.pool)
            .await
            .unwrap();
            if disposition == "confirmed" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await;
    stop.send(true).unwrap();
    sweep.await.unwrap();
    if check.is_err() {
        let receipt: Value = sqlx::query_scalar(
            "SELECT jsonb_build_object('disposition',d.disposition,'receipt',d.response,
               'checks',i.checks,'wait_reason',i.wait_reason,'released',i.released_at,
               'holds_task',a.holds_task) FROM dashboard_operations d
             JOIN owner_task_retry_intents i USING(operation_id)
             JOIN execution_attempts a ON a.attempt_id=i.predecessor WHERE d.operation_id=$1",
        )
        .bind(original)
        .fetch_one(&h.pool)
        .await
        .unwrap();
        panic!("durable original retry did not confirm: {receipt}");
    }
    assert!(!env.holds_task().await);
    let (reason, evidence): (String, Value) = sqlx::query_as("SELECT reason,evidence FROM profiled_auto_settlements WHERE report_id=$1 AND disposition='rework_required'")
        .bind(report).fetch_one(&h.pool).await.unwrap();
    assert_eq!(reason, "branch_publication_rejected");
    assert_eq!(evidence["owner_operation_id"], json!(original));
    assert_eq!(evidence["publication_operation_id"], json!(publication));
    assert_eq!(evidence["head"], json!(head));
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
}

#[cfg(feature = "project_environments")]
#[tokio::test]
async fn successor_needs_requires_an_exact_quiescent_predecessor() {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let h = RetryHistory::new().await;
    let env = &h.env;
    let project = env.f.selection.lineage.project_id;
    let version = env.expected_version.to_string();
    let publication = Uuid::new_v4();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms) VALUES($1,$2,1,$3,'branch.publish',$4,0,$5,'refused','{\"reason\":\"unreachable\"}',$6,$6)")
        .bind(publication).bind(h.namespace).bind(publication.to_string())
        .bind(h.task.to_string()).bind(json!({"result_ready":{"task_id":h.task,"project_id":project,"attempt_id":h.attempt,"result_id":h.result},"result_head":"4".repeat(40)}))
        .bind(NOW as i64).execute(&h.pool).await.unwrap();

    let act = |kind: &str, version: String, needs: Option<Value>| {
        let id = Uuid::new_v4();
        let mut action = json!({"operation_id":id,"kind":kind,
            "subject":{"type":"task","id":h.task,"revision":version},"expected_versions":{"task":version},
            "payload":{"operation_id":id,"project_id":project,"expected_version":version}});
        if let Some(needs) = needs {
            action["payload"]["needs"] = needs;
        }
        async move {
            let response = aq_server::build_admin_router(env.f.state.clone())
                .oneshot(
                    axum::http::Request::post("/api/v1/actions")
                        .header("x-aq-dev-email", "owner@localhost")
                        .header("x-aq-request", "1")
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(action.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            serde_json::from_slice::<Value>(
                &response.into_body().collect().await.unwrap().to_bytes(),
            )
            .unwrap()
        }
    };
    let set_needs = || {
        act(
            "task.needs.set",
            version.clone(),
            Some(json!(["terminal-test"])),
        )
    };

    let uncertain = set_needs().await;
    assert_eq!(uncertain["data"]["disposition"], "rejected", "{uncertain}");
    sqlx::query("UPDATE playbook_host_operations SET request=request || '{\"answer_note\":\"remote_rejected\"}'::jsonb WHERE operation_id=$1")
        .bind(publication).execute(&h.pool).await.unwrap();

    let running = h.record("branch.publish", "running", h.result).await;
    let blocked = set_needs().await;
    assert_eq!(blocked["data"]["disposition"], "rejected", "{blocked}");
    sqlx::query("DELETE FROM playbook_host_operations WHERE operation_id=$1")
        .bind(running)
        .execute(&h.pool)
        .await
        .unwrap();

    let accepted = set_needs().await;
    assert_eq!(accepted["data"]["disposition"], "confirmed", "{accepted}");
    let raw: Vec<u8> = sqlx::query_scalar(
        "SELECT i.body FROM dashboard_graph_intents i JOIN dashboard_operations d USING(operation_id)
         WHERE d.kind='task.needs.set' AND d.disposition='confirmed'",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    let patch: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(
        patch["operations"][0]["expected_version"],
        env.expected_version
    );
    assert_eq!(
        patch["operations"][0]["patch"]["metadata"]["aq:needs"],
        json!(["terminal-test"])
    );
    assert!(env.holds_task().await);
    let mut db = h.pool.acquire().await.unwrap();
    let observed = env.expected_version as i64;
    for (revision, blocks) in [(observed, true), (observed + 1, false)] {
        assert_eq!(
            aq_machine_control::task_needs::blocks_observation(
                &mut db,
                (project, h.task, revision)
            )
            .await
            .unwrap(),
            blocks
        );
    }
    drop(db);

    super::super::replacement::seed_native_offer_clock(&h.pool, h.attempt).await;
    h.seed_pinned_export(project).await;
    let stale = act("task.retry", version, None).await;
    assert_eq!(stale["data"]["disposition"], "conflict", "{stale}");
    let retry = act("task.retry", (observed + 1).to_string(), None).await;
    assert_eq!(retry["data"]["disposition"], "confirmed", "{retry}");
    assert!(!env.holds_task().await);
}

/// A result returned because its required checks failed leaves the next
/// attempt a task comment with what the checks showed: the check's name and
/// page, the failed test and its panic line. Once per result.
#[tokio::test]
async fn a_checks_failed_return_posts_what_the_failed_checks_showed() {
    let env = Box::pin(held_retry_env(
        aq_admission::transport::ProcessOutcome::Failed,
    ))
    .await;
    let history = RetryHistory::of(env).await;
    let thread = aq_task_comments::Thread {
        project_id: history.env.f.selection.lineage.project_id,
        task_id: history.task,
    };
    history
        .record("pull_request.await_checks", "failed", history.result)
        .await;
    let page = "https://github.com/Acme/widgets/actions/runs/5/job/9";
    let panic = "thread 'playbook_host9::delivery::posts' panicked at crates/aq-server/tests/it_playbook/playbook_host9/delivery.rs:212:5:";
    let log = format!(
        "== tests (feature-on runs) ==\n{page}\nFAIL [   1.034s] aq-server::it_playbook playbook_host9::delivery::posts\n{panic}\nassertion failed: posted"
    );
    history.failed_log("4".repeat(40), log).await;
    for _ in 0..2 {
        assert_eq!(
            super::send_back(&history.env, "checks_failed").await,
            Settled::Returned
        );
    }
    let (comments, _) = aq_task_comments::list(&history.pool, thread, None, 20)
        .await
        .unwrap();
    let posted: Vec<_> = (comments.iter())
        .filter(|c| (c.body.as_deref()).is_some_and(|b| b.contains("required checks failed")))
        .collect();
    assert_eq!(posted.len(), 1, "{comments:?}");
    let body = posted[0].body.as_deref().unwrap();
    for shown in [
        "tests (feature-on runs)",
        page,
        "playbook_host9::delivery::posts",
        panic,
        "untrusted",
        &"4".repeat(40),
    ] {
        assert!(body.contains(shown), "{shown} not in {body}");
    }
    assert_eq!(
        posted[0].author,
        aq_task_comments::Author::System {
            component: "aq.swarm".into()
        }
    );
}

/// Task d5ee42e1: a retried result whose merge of current main conflicted is
/// returned with a task comment that names main's head, the retained commit
/// and the conflicting paths, for the next attempt. Once per result.
#[tokio::test]
async fn a_stale_checks_conflict_return_posts_the_conflicting_paths() {
    let env = Box::pin(held_retry_env(
        aq_admission::transport::ProcessOutcome::Failed,
    ))
    .await;
    let history = RetryHistory::of(env).await;
    let thread = aq_task_comments::Thread {
        project_id: history.env.f.selection.lineage.project_id,
        task_id: history.task,
    };
    let wait = history
        .record("pull_request.await_checks", "conflict", history.result)
        .await;
    let main = "5".repeat(40);
    let detail = format!(
        "Required checks (lint) failed on {}, which lacks main head {main}. Conflicting paths: src/lib.rs, docs/a.md.",
        "4".repeat(40)
    );
    sqlx::query("UPDATE playbook_host_operations SET request=request||jsonb_build_object('answer_note',$2::text) WHERE operation_id=$1")
        .bind(wait)
        .bind(format!("{}: {detail}", aq_delivery::commands::STALE_CHECKS_CONFLICT))
        .execute(&history.pool)
        .await
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            super::send_back(&history.env, "merge_conflict").await,
            Settled::Returned
        );
    }
    let (comments, _) = aq_task_comments::list(&history.pool, thread, None, 20)
        .await
        .unwrap();
    let posted: Vec<_> = (comments.iter())
        .filter(|c| (c.body.as_deref()).is_some_and(|b| b.contains("does not merge")))
        .collect();
    assert_eq!(posted.len(), 1, "{comments:?}");
    let body = posted[0].body.as_deref().unwrap();
    for shown in [
        "src/lib.rs, docs/a.md",
        main.as_str(),
        &"4".repeat(40),
        &history.result.to_string(),
    ] {
        assert!(body.contains(shown), "{shown} not in {body}");
    }
    assert_eq!(
        posted[0].author,
        aq_task_comments::Author::System {
            component: "aq.swarm".into()
        }
    );
}

#[path = "owner_retry/failed_checkpoint.rs"]
mod failed_checkpoint;
#[path = "owner_retry/offline_holder.rs"]
mod offline_holder;
