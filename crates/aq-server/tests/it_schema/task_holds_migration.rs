//! R6 M6: a lost attempt held before migration 0106 (#117 recorded `held_reason` and posted its
//! system comment) becomes a task hold with that comment, so the task is never commented twice;
//! a hold whose comment was never posted gets exactly one.
use aq_machine_control::holds::{self, Decision};
use aq_server::test_support::{TestDb, migrate_profile};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

/// A held lost attempt of `task` at format 105, with the #117 comment when `commented`.
async fn lost_hold(pool: &PgPool, project: Uuid, task: Uuid, commented: bool) -> Uuid {
    let (attempt, node) = (Uuid::new_v4(), Uuid::new_v4());
    let state = json!({"offer":{"manifest":{"bindings":{"project_id":project}}}});
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,TRUE,$6)")
        .bind(attempt).bind(task).bind(node).bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(state)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO lost_attempt_releases(attempt_id,node_id,proof_kind,proof,reason,charged,receipt_digest,recorded_at,held_reason) VALUES($1,$2,'cgroup_teardown','{}','lost_after_crash',TRUE,$3,now(),'lineage_retry_budget_exhausted')")
        .bind(attempt).bind(node).bind("a".repeat(64))
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    if commented {
        let body = format!(
            "AQ: this task is held. Its last attempt ({attempt}) was lost after a crash and its retry budget is exhausted after lost attempts (hold reason: lineage_retry_budget_exhausted). An owner can retire the task or release the hold."
        );
        // As that server stored it: today's comments also say whether they are input.
        sqlx::query("INSERT INTO task_comments(comment_id,project_id,task_id,author_kind,author_ref,body,created_at,revision) VALUES($1,$2,$3,'system',$4,$5,now(),1)")
            .bind(aq_machine_control::lost::hold_comment_id(attempt))
            .bind(project)
            .bind(task)
            .bind(json!({"kind":"system","component":"aq.swarm"}))
            .bind(&body)
            .execute(pool)
            .await
            .unwrap();
    }
    attempt
}
async fn comments(pool: &PgPool, task: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM task_comments WHERE task_id=$1 AND author_kind='system'",
    )
    .bind(task)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn pre_0106_lost_holds_become_task_holds_without_a_second_comment() {
    let db = TestDb::create().await;
    let pool = db.pool().await;
    migrate_profile(&pool, 105).await.unwrap();
    let project = Uuid::new_v4();
    let (posted, unposted) = (Uuid::new_v4(), Uuid::new_v4());
    let attempt = lost_hold(&pool, project, posted, true).await;
    lost_hold(&pool, project, unposted, false).await;
    assert_eq!(comments(&pool, posted).await, 1);

    let _store = db.store().await;
    let rows: Vec<(Uuid, Uuid, String, bool)> = sqlx::query_as(
        "SELECT task_id,comment_id,reason,commented FROM task_holds_current ORDER BY commented DESC",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(
        rows[0],
        (
            posted,
            aq_machine_control::lost::hold_comment_id(attempt),
            "lineage_retry_budget_exhausted".to_owned(),
            true
        ),
        "the #117 comment is the hold's"
    );
    assert_eq!((rows[1].0, rows[1].3), (unposted, false));

    // The next poll's decision for either task posts nothing twice.
    let at = chrono::Utc::now();
    for task in [posted, unposted] {
        for _ in 0..2 {
            let d = Decision {
                project,
                task,
                reason: "lineage_retry_budget_exhausted",
                seen: 1,
                attempt: None,
            };
            holds::hold(&pool, Some(d), at).await;
        }
    }
    assert_eq!(comments(&pool, posted).await, 1, "no second comment");
    assert_eq!(
        comments(&pool, unposted).await,
        1,
        "the unposted hold gets one"
    );
    let mut conn = pool.acquire().await.unwrap();
    let counted = holds::counts(&mut conn, &[project]).await.unwrap();
    assert_eq!(
        counted,
        [(project, "lineage_retry_budget_exhausted".to_owned(), 2)]
    );
}

#[tokio::test]
async fn owner_holds_keep_their_start_time_on_claim_release_and_refuse_new_attempts() {
    let db = TestDb::create().await;
    let pool = db.pool().await;
    migrate_profile(&pool, 105).await.unwrap();
    let (project, task) = (Uuid::new_v4(), Uuid::new_v4());
    let attempt = lost_hold(&pool, project, task, false).await;
    let _store = db.store().await;
    // lost_hold's pre-migration fixture deliberately omitted its node under replica mode.
    // Supply it before testing an ordinary new-attempt INSERT with all triggers enabled.
    sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at) SELECT node_id,'held-task-fixture','fixture-hash','test',1,now() FROM execution_attempts WHERE attempt_id=$1")
        .bind(attempt).execute(&pool).await.unwrap();
    // Every hold that names an event other than a new attempt survives claim release.
    for reason in [
        json!({"on":"setting","setting":"max_cost_microunits","value":null}),
        json!({"on":"limit_or_input","setting":"max_attempts","value":null,"input":null,"graph_version":null}),
        json!({"on":"input","input":null,"graph_version":null}),
        json!({"on":"fleet_or_input","input":null,"fleet":null,"graph_version":null}),
        json!({"on":"command","command":"task.resume"}),
    ] {
        sqlx::query("UPDATE task_holds SET ends_on=$2 WHERE task_id=$1")
            .bind(task)
            .bind(&reason)
            .execute(&pool)
            .await
            .unwrap();
        let original = holds::current(&pool, project, task).await.unwrap().unwrap();
        sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
            .bind(attempt)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            holds::current(&pool, project, task).await.unwrap().unwrap(),
            original,
            "{reason}"
        );
        let insert = sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) SELECT gen_random_uuid(),task_id,node_id,gen_random_uuid(),gen_random_uuid(),false,state FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt).execute(&pool).await;
        assert!(
            matches!(insert, Err(sqlx::Error::Database(ref e)) if e.code().as_deref()==Some("23514")),
            "{reason}: {insert:?}"
        );
        assert_eq!(
            holds::current(&pool, project, task).await.unwrap().unwrap(),
            original
        );
        // Restore only this legacy fixture's claim to exercise each release predicate.
        sqlx::query("UPDATE execution_attempts SET holds_task=true WHERE attempt_id=$1")
            .bind(attempt)
            .execute(&pool)
            .await
            .unwrap();
        // The expiry owner shares this flag with explicit abandonment. The flag alone
        // must not clear an owner gate without an explicit disposition receipt.
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT set_config('aq.stopped_disposition_owner','1',true)")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
            .bind(attempt)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            holds::current(&pool, project, task).await.unwrap().unwrap(),
            original
        );
        sqlx::query("UPDATE execution_attempts SET holds_task=true WHERE attempt_id=$1")
            .bind(attempt)
            .execute(&pool)
            .await
            .unwrap();
    }
    // A transient hold continues to clear, preserving legitimate automatic recovery.
    sqlx::query("UPDATE task_holds SET reason='replacement_successor_stuck',ends_on='{\"on\":\"new_attempt\"}' WHERE task_id=$1")
        .bind(task)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        holds::current(&pool, project, task)
            .await
            .unwrap()
            .is_none()
    );
    // The driver can release a held result before scheduling projects a task hold.
    // Synthetic head only: this tests gate persistence, not result admission.
    let result = Uuid::new_v4();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_result_heads(attempt_id,report_id) VALUES($1,$2)")
        .bind(attempt)
        .bind(result)
        .execute(&mut *tx)
        .await
        .unwrap();
    // A historical timer abandonment is not an explicit owner release of this gate.
    let (operation, actor) = (Uuid::new_v4(), Uuid::new_v4());
    let receipt = json!({"operation_id":operation,"attempt_id":attempt,"task_id":task,
        "actor_id":actor,"disposition":"abandoned","reason":"hold_expired",
        "stop_receipt_digest":"0".repeat(64),"recorded_at_ms":1});
    sqlx::query("INSERT INTO profiled_stopped_dispositions(attempt_id,task_id,operation_id,actor_id,receipt) VALUES($1,$2,$3,$4,$5)")
        .bind(attempt).bind(task).bind(operation).bind(actor).bind(receipt)
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','not_mergeable',1)")
        .bind(result).bind(task).execute(&pool).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        holds::gate(&mut conn, task).await.unwrap(),
        None,
        "ordinary merge-readiness holds can still expire"
    );
    drop(conn);
    // Synthetic operation tied to this report, as complete_wait records a dequeue.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let operation = Uuid::new_v4();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms) VALUES($1,$2,1,$3,'pull_request.merge',$4,0,$5,'not_mergeable','{}',1,1)")
        .bind(operation).bind(Uuid::new_v4()).bind(operation.to_string()).bind(task.to_string())
        .bind(json!({"result_ready":{"result_id":result},"pull_request_intervention":"dequeue"}))
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    sqlx::query("UPDATE playbook_host_operations SET request=jsonb_set(request,'{result_ready,result_id}',to_jsonb($2::text)) WHERE operation_id=$1")
        .bind(operation).bind(Uuid::new_v4().to_string()).execute(&pool).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        holds::gate(&mut conn, task).await.unwrap(),
        None,
        "a dequeue of another report must not fence this result"
    );
    sqlx::query("UPDATE playbook_host_operations SET request=jsonb_set(request,'{result_ready,result_id}',to_jsonb($2::text)) WHERE operation_id=$1")
        .bind(operation).bind(result.to_string()).execute(&mut *conn).await.unwrap();
    drop(conn);
    for (reason, expected) in [
        ("policy", "delivery_policy_held"),
        ("supervisor_dequeued", "delivery_policy_held"),
        ("delivery_result_not_deliverable", "delivery_policy_held"),
        ("not_mergeable", "delivery_policy_held"),
        ("returns_exhausted", "returns_exhausted"),
        ("owner_draft", "delivery_policy_held"),
        ("actorless_lineage", "delivery_policy_held"),
    ] {
        sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held',$3,1) ON CONFLICT(result_id) DO UPDATE SET decision='held',reason=EXCLUDED.reason,update_from_main=NULL")
            .bind(result).bind(task).bind(reason).execute(&pool).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(holds::gate(&mut conn, task).await.unwrap(), Some(expected));
        let insert = sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) SELECT gen_random_uuid(),task_id,node_id,gen_random_uuid(),gen_random_uuid(),false,state FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt).execute(&mut *conn).await;
        assert!(
            matches!(insert, Err(sqlx::Error::Database(ref e)) if e.code().as_deref()==Some("23514")),
            "{reason}: {insert:?}"
        );
        // A recorded explicit work.return ends the result gate.
        sqlx::query("UPDATE delivery_decisions SET decision='returned',update_from_main=false WHERE result_id=$1")
            .bind(result)
            .execute(&mut *conn)
            .await
            .unwrap();
        assert_eq!(holds::gate(&mut conn, task).await.unwrap(), None);
    }
    sqlx::query("UPDATE delivery_decisions SET decision='held',reason='policy',update_from_main=NULL WHERE result_id=$1")
        .bind(result)
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    // The alternate historical receipt represents an explicit owner disposition.
    sqlx::query("UPDATE profiled_stopped_dispositions SET receipt=jsonb_set(receipt,'{reason}',to_jsonb($2::text)) WHERE attempt_id=$1")
        .bind(attempt).bind("owner explicitly releases this held task").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(holds::gate(&mut conn, task).await.unwrap(), None);
    drop(conn);
    // Starting fresh is another explicit retry command, not an automatic recovery.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_stopped_dispositions SET receipt=jsonb_set(receipt,'{reason}',to_jsonb($2::text)) WHERE attempt_id=$1")
        .bind(attempt).bind("hold_expired").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        holds::gate(&mut conn, task).await.unwrap(),
        Some("delivery_policy_held")
    );
    sqlx::query("INSERT INTO task_fresh_starts(attempt_id,task_id,operation_id,released_attempt_id,hold_code,reason,actor,recorded_at_ms,project_revision) VALUES($1,$2,$3,$1,'replacement_after_unpublished_delivery_needs_new_source','owner starts fresh','owner@localhost',2,1)")
        .bind(attempt).bind(task).bind(Uuid::new_v4()).execute(&mut *conn).await.unwrap();
    assert_eq!(holds::gate(&mut conn, task).await.unwrap(), None);
}

#[tokio::test]
async fn revision_holds_are_released_with_a_receipt_without_releasing_attempt_claims() {
    // Keep the upgrade boundary in sync with the migration renumbering script.
    const REVISION_HOLDS_FORMAT: u32 = 302;
    let db = TestDb::create().await;
    let pool = db.pool().await;
    migrate_profile(&pool, REVISION_HOLDS_FORMAT - 1)
        .await
        .unwrap();
    let project = Uuid::new_v4();
    let task = Uuid::new_v4();
    let attempt = lost_hold(&pool, project, task, false).await;
    let comment = Uuid::new_v4();
    sqlx::query("INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at) VALUES($1,$2,1,$3,'replacement_project_revision_changed',$4,'legacy revision hold',now())")
        .bind(comment).bind(task).bind(project).bind(attempt)
        .execute(&pool).await.unwrap();
    let other = Uuid::new_v4();
    let other_attempt = lost_hold(&pool, project, other, false).await;
    sqlx::query("INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at) VALUES($1,$2,1,$3,'lineage_retry_budget_exhausted',$4,'budget hold',now())")
        .bind(Uuid::new_v4()).bind(other).bind(project).bind(other_attempt)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO task_offer_refusals(task_id,project_id,refusal,recorded_at_ms) VALUES($1,$2,$3,1)")
        .bind(task).bind(project)
        .bind(json!({"code":"source_observation","reason":"binding_changed"}))
        .execute(&pool).await.unwrap();
    migrate_profile(&pool, REVISION_HOLDS_FORMAT).await.unwrap();
    let refusals: i64 = sqlx::query_scalar("SELECT count(*) FROM task_offer_refusals")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(refusals, 0);
    let source_receipts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task_revision_refusal_releases WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(source_receipts, 1);
    let holds: Vec<Uuid> = sqlx::query_scalar("SELECT task_id FROM task_holds_current")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(holds, [other]);
    let receipt: (Uuid, Uuid, Uuid, String) = sqlx::query_as(
        "SELECT comment_id,task_id,attempt_id,reason FROM task_revision_hold_releases",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        receipt,
        (comment, task, attempt, "reevaluate_current_settings".into())
    );
    let claims: i64 =
        sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE holds_task")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        claims, 2,
        "stop and effect reconciliation still own claim release"
    );
    assert!(
        sqlx::query("DELETE FROM task_revision_hold_releases")
            .execute(&pool)
            .await
            .is_err()
    );
    migrate_profile(&pool, REVISION_HOLDS_FORMAT).await.unwrap();
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM task_revision_hold_releases")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(receipts, 1);
}
