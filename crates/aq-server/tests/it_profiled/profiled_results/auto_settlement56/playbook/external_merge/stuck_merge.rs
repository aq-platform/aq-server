//! Task a013e310 (aq-worker task f13f3ebb, result f2980964): the playbook's
//! own `pull_request.merge` (operation 746293d7) recorded the merge of PR 233
//! at the retained head, but stayed running, so the playbook never reached
//! `work.complete`. The result kept no delivery decision, the attempt held the
//! task, and `result.delivery.merged` refused because the merge was already
//! recorded. The recorded merge now settles the result once, and the merge
//! operation then answers `merged`.
use super::*;
use aq_server::playbooks::{
    domain::delivery_decisions::{self as decisions, RECORDED_MERGE_GRACE_MS},
    host_adapters::ServerSettlement,
};

const MERGED_AT: i64 = NOW as i64 - RECORDED_MERGE_GRACE_MS - 1;

impl Case {
    /// The stuck state: a running playbook merge that recorded its merge.
    async fn running_playbook_merge(&self) -> Uuid {
        let (namespace, operation) = (Uuid::new_v4(), Uuid::new_v4());
        sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest) VALUES($1,1,'delivery',$2,$3,$4,repeat('a',64),repeat('b',64))")
            .bind(namespace).bind(Uuid::new_v4()).bind(self.id.project_id).bind(self.env.f.actor)
            .execute(&self.pool).await.unwrap();
        sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,created_at_ms) VALUES($1,$2,1,'merge-233','pull_request.merge',$3,0,'{}','running',$4)")
            .bind(operation).bind(namespace).bind(self.id.task_id.to_string()).bind(MERGED_AT - 1)
            .execute(&self.pool).await.unwrap();
        sqlx::query("INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,attempt_id,result_id,pull_request,target,target_ref,expected_head_sha,merge_sha,observed_at_ms) VALUES($1,$2,$3,$4,$5,233,$6,'refs/heads/main',$7,$8,$9)")
            .bind(operation).bind(self.id.project_id).bind(self.id.task_id).bind(self.id.attempt_id)
            .bind(self.id.report_id).bind(serde_json::to_value(&self.target).unwrap())
            .bind(&self.id.head).bind("2ca3bbfa".repeat(5)).bind(MERGED_AT)
            .execute(&self.pool).await.unwrap();
        operation
    }
    async fn decision(&self) -> Option<String> {
        sqlx::query_scalar("SELECT decision FROM delivery_decisions WHERE result_id=$1")
            .bind(self.id.report_id)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }
    async fn merge_settled(&self, operation: Uuid) -> bool {
        let mut conn = self.pool.acquire().await.unwrap();
        decisions::merge_settled(&mut conn, operation, self.id.report_id)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a013e310_a_recorded_playbook_merge_settles_its_held_result_once() {
    let c = Box::pin(Case::new()).await;
    let operation = c.running_playbook_merge().await;
    let port = ServerSettlement(c.env.f.state.clone());
    // Reproduced: merge recorded, no decision, merge running, task held.
    assert!(c.env.holds_task().await);
    assert_eq!(c.decision().await, None);
    assert!(!c.merge_settled(operation).await);
    let Verdict::Merged(merged) = c.verify(&c.id.head.clone(), &NoLineage).await else {
        panic!("the exact retained head merged")
    };
    assert!(matches!(
        c.record(Uuid::new_v4(), &merged).await,
        Err(aq_delivery::DeliveryError::InvalidInput(
            "delivery already recorded a merge of this result"
        ))
    ));

    // Within the grace the running merge may still finish on its own.
    let early = decisions::settle_recorded_merges(&port, &c.pool, NOW as i64, MERGED_AT - 1);
    assert!(early.await.unwrap().is_empty());
    assert!(c.env.holds_task().await);

    // After it, the recorded merge settles the result and the attempt.
    let settled = decisions::settle_recorded_merges(&port, &c.pool, NOW as i64, MERGED_AT);
    assert_eq!(settled.await.unwrap(), vec![c.id.task_id]);
    assert!(!c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(c.decision().await.as_deref(), Some("completed"));
    // The merge operation then answers `merged` and the run reaches work.complete.
    assert!(c.merge_settled(operation).await);

    // Idempotent: nothing is found or settled again, and the result.delivery.merged
    // repair answers the recorded settlement instead of refusing.
    let again = decisions::settle_recorded_merges(&port, &c.pool, NOW as i64, MERGED_AT);
    assert!(again.await.unwrap().is_empty());
    let ids = (c.id.task_id, c.id.report_id);
    for _ in 0..2 {
        let repaired = decisions::settle_recorded_merge(&port, &c.pool, NOW as i64, ids);
        assert_eq!(repaired.await.unwrap().as_deref(), Some("completed"));
    }
    assert_eq!(complete(&c.env).await, Settled::Completed);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
}

/// The repair the owner's `result.delivery.merged` runs settles a stuck
/// result directly, with no grace, and a result with no recorded merge is
/// not settled.
#[tokio::test]
async fn a013e310_the_owner_repair_settles_a_recorded_merge_and_nothing_else() {
    let c = Box::pin(Case::new()).await;
    let port = ServerSettlement(c.env.f.state.clone());
    let ids = (c.id.task_id, c.id.report_id);
    let unmerged = decisions::settle_recorded_merge(&port, &c.pool, NOW as i64, ids);
    assert_eq!(unmerged.await.unwrap(), None);
    assert!(c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 0);

    let operation = c.running_playbook_merge().await;
    let repaired = decisions::settle_recorded_merge(&port, &c.pool, NOW as i64, ids);
    assert_eq!(repaired.await.unwrap().as_deref(), Some("completed"));
    assert!(!c.env.holds_task().await);
    assert!(c.merge_settled(operation).await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn revision_review_includes_the_current_report_and_only_its_own_verified_merge() {
    use sqlx::Row;
    let c = Box::pin(Case::new()).await;
    let id = &c.id;
    sqlx::query("INSERT INTO task_holds(comment_id,project_id,task_id,attempt_id,attempts,reason,comment_body,held_at)
        VALUES($1,$2,$3,$4,1,'replacement_project_revision_changed','test',to_timestamp(1))")
        .bind(Uuid::new_v4()).bind(id.project_id).bind(id.task_id).bind(id.attempt_id).execute(&c.pool).await.unwrap();
    let gate = || async {
        sqlx::query(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/stall/followthrough/holds.sql"
        )))
        .bind(NOW as i64)
        .fetch_all(&c.pool)
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.get::<Uuid, _>("task_id") == id.task_id)
        .unwrap()
    };
    let before = gate().await;
    assert_eq!(
        before.get::<Option<Uuid>, _>("report_id"),
        Some(id.report_id)
    );
    assert_eq!(
        before.get::<String, _>("reason"),
        "replacement_project_revision_changed"
    );
    let mut tx = c.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL aq.settlement_owner='aq.settlement-owner.auto.1'")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_auto_settlements(report_id,attempt_id,policy_actor,disposition,reason,evidence,operation_id,workspace_id,task_id,expected_version,expected_content_revision,payload_bytes,created_at_ms,updated_at_ms)
        VALUES($1,$2,'aq.settlement.default-policy@1','held','graph_version_conflict','{}',$3,$4,$5,11,11,$6,1,1)")
        .bind(id.report_id).bind(id.attempt_id).bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(id.task_id).bind(b"{}".as_slice()).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    sqlx::query("INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,attempt_id,result_id,pull_request,target,target_ref,expected_head_sha,merge_sha,observed_at_ms)
        VALUES($1,$2,$3,$4,$5,999,'{}','refs/heads/main',$6,$7,$8)")
        .bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(id.task_id).bind(id.attempt_id).bind(id.report_id)
        .bind(&id.head).bind("a".repeat(40)).bind(MERGED_AT).execute(&c.pool).await.unwrap();
    assert!(!gate().await.get::<String, _>("evidence").contains("#999"));
    use serde_json::json;
    let now = NOW as i64;
    sqlx::query("INSERT INTO task_attempt_recovery(project_id,project_revision,task_id,attempt_id,blocker,owner,action,next_check_at_ms,last_checked_at_ms)
        SELECT project_id,revision,$2,$3,'replacement_project_revision_changed','project_supervisor','review_project_revision',$4,$5
        FROM project_execution_bindings WHERE project_id=$1")
        .bind(id.project_id).bind(id.task_id).bind(id.attempt_id).bind(now+1000).bind(now-1000)
        .execute(&c.pool).await.unwrap();
    let cause = aq_stall_ladder::followthrough::holds::review(
        id.project_id,
        id.task_id,
        before.get("identity"),
        "merged_graph_version_conflict".into(),
        100,
        String::new(),
    );
    let finding = json!({
        "cause":cause,
        "owner":{"kind":"project_supervisor"}, "status":{"kind":"escalated"},
        "next_check_ms":now+5000
    });
    sqlx::query(
        "INSERT INTO supervisor_followthrough(singleton,ledger) VALUES(true,$1)
        ON CONFLICT(singleton) DO UPDATE SET ledger=excluded.ledger",
    )
    .bind(json!({"findings":{"review":finding}}))
    .execute(&c.pool)
    .await
    .unwrap();
    let read = || async {
        aq_human_work::recovery::read(
            &c.pool,
            id.project_id,
            id.task_id,
            now,
            &serde_json::json!({"state":"held"}),
        )
        .await
        .unwrap()
        .unwrap()
    };
    let pending = read().await;
    assert_eq!(pending["action"], "review_project_revision");
    assert_eq!(pending["blocked_since"], "1970-01-01T00:00:01.000Z");
    assert!(pending["last_checked_at"].is_string());
    c.running_playbook_merge().await;
    let merged = read().await;
    assert_eq!(
        merged["action"],
        "review_merged_work_against_current_task_version"
    );
    assert_eq!(merged["owner"], "global_supervisor");
    assert_ne!(merged["next_check_at"], pending["next_check_at"]);
    assert!(merged["last_progress_at"].is_string());
    sqlx::query("UPDATE task_attempt_recovery SET last_checked_at_ms=$2 WHERE attempt_id=$1")
        .bind(id.attempt_id)
        .bind(now)
        .execute(&c.pool)
        .await
        .unwrap();
    let polled = read().await;
    assert_eq!(polled["last_progress_at"], merged["last_progress_at"]);
    assert_ne!(polled["last_checked_at"], merged["last_checked_at"]);
    let after = gate().await;
    assert_eq!(
        after.get::<String, _>("reason"),
        "merged_graph_version_conflict"
    );
    let proof = after.get::<String, _>("evidence");
    for expected in [
        "verified PR #233",
        "expected task v11",
        "replacement_project_revision_changed",
    ] {
        assert!(proof.contains(expected), "{proof}");
    }
    assert!(c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn delivery_policy_preserves_the_result_and_tracks_only_its_own_escalation() {
    use serde_json::json;
    let c = Box::pin(Case::new()).await;
    let id = &c.id;
    let now = NOW as i64;
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','not_mergeable',$3)")
        .bind(id.report_id).bind(id.task_id).bind(now-10000).execute(&c.pool).await.unwrap();
    // An existing schedule still has the old generic retry advice on upgrade.
    sqlx::query("INSERT INTO task_attempt_recovery(project_id,project_revision,task_id,attempt_id,blocker,owner,action,next_check_at_ms,last_checked_at_ms)
        SELECT project_id,revision,$2,$3,'delivery_policy_held','project_supervisor','inspect_retry_exhaustion',$4,$5
        FROM project_execution_bindings WHERE project_id=$1")
        .bind(id.project_id).bind(id.task_id).bind(id.attempt_id).bind(now+1000).bind(now-1000)
        .execute(&c.pool).await.unwrap();
    let read = || async {
        aq_human_work::recovery::read(
            &c.pool,
            id.project_id,
            id.task_id,
            now,
            &serde_json::json!({"state":"held"}),
        )
        .await
        .unwrap()
        .unwrap()
    };
    let prior = read().await;
    assert_eq!(prior["action"], "verify_pull_request_and_checks");
    for (identity, reason, owner) in [
        (Uuid::new_v4(), "not_mergeable", "project_supervisor"),
        (id.report_id, "policy", "project_supervisor"),
        (id.report_id, "not_mergeable", "global_supervisor"),
    ] {
        let cause = aq_stall_ladder::followthrough::holds::review(
            id.project_id,
            id.task_id,
            identity,
            reason.into(),
            100,
            String::new(),
        );
        let finding = json!({"cause":cause,"owner":{"kind":"project_supervisor"},"status":{"kind":"escalated"},"next_check_ms":now+5000});
        sqlx::query(
            "INSERT INTO supervisor_followthrough(singleton,ledger) VALUES(true,$1)
            ON CONFLICT(singleton) DO UPDATE SET ledger=excluded.ledger",
        )
        .bind(json!({"findings":{"review":finding}}))
        .execute(&c.pool)
        .await
        .unwrap();
        let view = read().await;
        assert_eq!(view["owner"], owner, "{view}");
        assert_eq!(view["action"], prior["action"]);
        assert_eq!(view["last_progress_at"], prior["last_progress_at"]);
        assert_eq!(view["last_checked_at"], prior["last_checked_at"]);
    }
    sqlx::query("UPDATE task_attempt_recovery SET owner='aq_worker',action='verify_retained_source' WHERE attempt_id=$1")
        .bind(id.attempt_id).execute(&c.pool).await.unwrap();
    let worker = read().await;
    assert_eq!(worker["owner"], "aq_worker");
    assert_eq!(worker["action"], "verify_retained_source");
    assert!(c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 0);
}

async fn hold_result(c: &Case, reason: &str) {
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,detail,decided_at_ms) VALUES($1,$2,'held',$3,'pre-merge conflict finding',1)")
        .bind(c.id.report_id).bind(c.id.task_id).bind(reason).execute(&c.pool).await.unwrap();
}

#[tokio::test]
async fn verified_external_merge_supersedes_policy_hold_with_audit() {
    let c = Box::pin(Case::new()).await;
    hold_result(&c, "policy").await;
    sqlx::query("INSERT INTO task_holds(comment_id,project_id,task_id,attempt_id,attempts,reason,comment_body,held_at)
        VALUES($1,$2,$3,$4,1,'delivery_policy_held','pre-merge conflict',to_timestamp(1))")
        .bind(Uuid::new_v4()).bind(c.id.project_id).bind(c.id.task_id).bind(c.id.attempt_id)
        .execute(&c.pool).await.unwrap();

    let Verdict::Merged(merged) = c.verify(&c.id.head.clone(), &NoLineage).await else {
        panic!("expected exact merge")
    };
    let operation = Uuid::new_v4();
    c.record(operation, &merged).await.unwrap();
    let port = ServerSettlement(c.env.f.state.clone());
    for _ in 0..2 {
        assert_eq!(
            decisions::settle_recorded_merge(
                &port,
                &c.pool,
                NOW as i64,
                (c.id.task_id, c.id.report_id)
            )
            .await
            .unwrap()
            .as_deref(),
            Some("completed")
        );
    }
    assert!(!c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    let audit: Value = sqlx::query_scalar(
        "SELECT to_jsonb(r) FROM delivery_merge_resolutions r WHERE result_id=$1",
    )
    .bind(c.id.report_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(audit["original_hold"]["reason"], "policy");
    assert_eq!(
        audit["original_task_hold"]["reason"],
        "delivery_policy_held"
    );
    let active: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM task_holds_current WHERE task_id=$1)")
            .bind(c.id.task_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert!(!active);
    assert_eq!(
        audit["original_hold"]["detail"],
        "pre-merge conflict finding"
    );
    assert_eq!(audit["merge_evidence"]["operation_id"], json!(operation));
    assert!(
        audit["reason"]
            .as_str()
            .unwrap()
            .contains(&operation.to_string())
    );
}

pub(super) async fn external_settlement(
    c: &Case,
    request: &Value,
) -> (axum::http::StatusCode, Value) {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;
    let response = aq_server::build_admin_router(c.env.f.state.clone())
        .oneshot(
            Request::post(format!(
                "/api/execution/attempts/{}/external-settlement",
                c.id.attempt_id
            ))
            .header("content-type", "application/json")
            .header("x-aq-dev-email", "owner@localhost")
            .header("x-aq-request", "1")
            .body(Body::from(request.to_string()))
            .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body =
        serde_json::from_slice(&to_bytes(response.into_body(), 262144).await.unwrap()).unwrap();
    (status, body)
}

#[tokio::test]
async fn published_verified_merge_accepts_external_settlement_and_replay() {
    let c = Box::pin(Case::new()).await;
    hold_result(&c, "policy").await;
    c.running_playbook_merge().await;
    let request = json!({"operation_id":Uuid::new_v4(),"published_head":"2ca3bbfa".repeat(5),"reason":"Verified PR merge"});
    let mut first = None;
    for _ in 0..2 {
        let (status, body) = external_settlement(&c, &request).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["delivery_decision"], "completed");
        if let Some(prior) = &first {
            assert_eq!(prior, &body);
        } else {
            first = Some(body);
        }
    }
    assert!(!c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
}

/// Task a931e165 (PR #839): the pull request merged at the exact published
/// head 8e928263 with merge commit 6ad9376e, and AQ recorded that merge. The
/// owner settled with the published head, which is neither the merge commit
/// nor the later synced main, and was refused
/// `published_head_not_verified_merge`. The exact head the verified merge
/// evidence binds now settles; a head without that evidence stays refused.
#[tokio::test]
async fn published_verified_merge_accepts_the_exact_merged_pull_request_head() {
    let c = Box::pin(Case::new()).await;
    hold_result(&c, "policy").await;
    c.running_playbook_merge().await;
    let unmerged = json!({"operation_id":Uuid::new_v4(),"published_head":"7".repeat(40),"reason":"Verified PR merge"});
    let (status, body) = external_settlement(&c, &unmerged).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "published_head_not_verified_merge", "{body}");
    assert!(c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 0);

    let request = json!({"operation_id":Uuid::new_v4(),"published_head":c.id.head,"reason":"Verified PR merge"});
    let mut first = None;
    for _ in 0..2 {
        let (status, body) = external_settlement(&c, &request).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["delivery_decision"], "completed");
        assert_eq!(body["published_head"], json!(c.id.head));
        if let Some(prior) = &first {
            assert_eq!(prior, &body);
        } else {
            first = Some(body);
        }
    }
    assert!(!c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn reconcile_settles_delivery_hold_and_reports_owner_gate_once() {
    let c = Box::pin(Case::new()).await;
    hold_result(&c, "policy").await;
    c.running_playbook_merge().await;
    let port = ServerSettlement(c.env.f.state.clone());
    assert_eq!(
        decisions::settle_recorded_merges(&port, &c.pool, NOW as i64, MERGED_AT)
            .await
            .unwrap(),
        vec![c.id.task_id]
    );
    drop(port);
    drop(c);
    let gated = Box::pin(Case::new()).await;
    hold_result(&gated, "policy").await;
    sqlx::query("INSERT INTO task_holds(comment_id,project_id,task_id,attempt_id,attempts,reason,comment_body,held_at)
        VALUES($1,$2,$3,$4,1,'replacement_project_revision_changed','owner scope review',to_timestamp(1))")
        .bind(Uuid::new_v4()).bind(gated.id.project_id).bind(gated.id.task_id).bind(gated.id.attempt_id)
        .execute(&gated.pool).await.unwrap();
    gated.running_playbook_merge().await;
    let port = ServerSettlement(gated.env.f.state.clone());
    for _ in 0..2 {
        assert!(
            decisions::settle_recorded_merges(&port, &gated.pool, NOW as i64, MERGED_AT)
                .await
                .unwrap()
                .is_empty()
        );
    }
    let findings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM delivery_notifications WHERE project_id=$1 AND identity_digest=$2",
    )
    .bind(gated.id.project_id)
    .bind(
        decisions::notify_key(&format!("verified_merge_unsettled/{}", gated.id.report_id)).unwrap(),
    )
    .fetch_one(&gated.pool)
    .await
    .unwrap();
    assert_eq!(findings, 1);
    let scope_held: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM task_holds_current WHERE task_id=$1 AND reason='replacement_project_revision_changed')")
        .bind(gated.id.task_id).fetch_one(&gated.pool).await.unwrap();
    assert!(scope_held);
    assert!(gated.env.holds_task().await);
    assert_eq!(gated.decision().await.as_deref(), Some("held"));
}

#[tokio::test]
async fn recorded_merge_of_different_head_does_not_complete() {
    let wrong = Box::pin(Case::new()).await;
    let forge = Forge {
        merged: wrong.task_pull(&"9".repeat(40)),
        alternate: None,
    };
    let delivery = Delivery::new(Arc::new(NoGit), Arc::new(forge));
    let Verdict::Merged(merged) = merge::task_branch_merge(&delivery, &wrong.target, &wrong.id)
        .await
        .unwrap()
    else {
        panic!("expected legacy task-branch evidence")
    };
    wrong.record(Uuid::new_v4(), &merged).await.unwrap();
    let port = ServerSettlement(wrong.env.f.state.clone());
    assert_eq!(
        decisions::settle_recorded_merge(
            &port,
            &wrong.pool,
            NOW as i64,
            (wrong.id.task_id, wrong.id.report_id)
        )
        .await
        .unwrap(),
        None
    );
    assert!(wrong.env.holds_task().await);
    assert_eq!(wrong.env.writes.load(Ordering::SeqCst), 0);
}
