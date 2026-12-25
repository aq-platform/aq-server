//! A handoff predecessor proven never started records no result. Its successor
//! inherits the most recent retained result of an earlier generation; without
//! one it is held with an owner action that `task.retry` performs.
use super::*;

const GENERATION: &str = "COALESCE((state#>>'{offer,binding,assignment_generation}')::BIGINT,(state#>>'{offer,attempt,generation}')::BIGINT)";

/// A handed-off attempt of `task`, one generation after `earlier`, that the
/// launch closure proved never started: no result, released, `not_started`.
async fn never_started(pool: &sqlx::PgPool, earlier: Uuid, task: Uuid, node: Uuid) -> Uuid {
    let attempt = Uuid::new_v4();
    let generation: Option<i64> = sqlx::query_scalar(&format!(
        "SELECT {GENERATION} FROM execution_attempts WHERE attempt_id=$1"
    ))
    .bind(earlier)
    .fetch_one(pool)
    .await
    .unwrap();
    let generation = generation.expect("the fixture attempt names its generation");
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,kind,holds_task,state)
         SELECT $1,$2,node_id,gen_random_uuid(),gen_random_uuid(),kind,FALSE,
                jsonb_set(state,'{offer,binding,assignment_generation}',to_jsonb($3::BIGINT))
           FROM execution_attempts WHERE attempt_id=$4",
    )
    .bind(attempt)
    .bind(task)
    .bind(generation + 1)
    .bind(earlier)
    .execute(&mut *tx)
    .await
    .unwrap();
    // Synthetic history: no launch chain backs the never-started attempt.
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let stop = json!({"kind":"not_started","receipt":common::profiled::artifact(&format!("aq.launch-closure/{attempt}"), b"closure")});
    sqlx::query(
        "INSERT INTO profiled_authority_hot(attempt_id,state,record_revision,authority_revision,grant_revision)
         SELECT $1,jsonb_set(jsonb_set(state,'{status}','\"finished\"'),'{stop}',$2),1,1,0
           FROM profiled_authority_hot WHERE attempt_id=$3",
    )
    .bind(attempt)
    .bind(stop)
    .bind(earlier)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO attempt_handoffs(attempt_id,node_id,reason,requested_at) VALUES($1,$2,'owner_stop',now())")
        .bind(attempt)
        .bind(node)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    attempt
}

async fn refusal(pool: &sqlx::PgPool, task: Uuid) -> Option<Value> {
    sqlx::query_scalar(
        "SELECT refusal FROM task_offer_refusals WHERE task_id=$1 AND refusal->>'code'='handoff_candidate_not_ready'",
    )
    .bind(task)
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// Observed 12-20: the gen-5 predecessor never started; the successor no longer
/// waits for its result but builds its candidate from the gen-4 retained result.
#[tokio::test]
async fn successor_of_a_never_started_predecessor_inherits_the_earlier_retained_result() {
    let h = handed(None).await;
    let pool = h.env.f.db.pool().await;
    let earlier = h.env.report.binding.attempt_id;
    let task = h.env.f.selection.lineage.task_id;
    let base = admitted(&h.env).await.resolved_object.hex;
    let predecessor = never_started(&pool, earlier, task, h.env.f.node.node_id).await;
    let candidate = "e".repeat(40);
    let peer = git_peer(
        pool.clone(),
        h.socket.clone(),
        vec![ready_candidate(&candidate)],
    )
    .await;
    let found = handoff::successor_base(&h.env.f.state, task, &replacement_of(predecessor))
        .await
        .unwrap()
        .expect("the earlier retained result is the handoff candidate");
    let sent = peer.await.unwrap();
    assert_eq!(found.oid, candidate);
    assert_eq!(found.predecessor, predecessor);
    assert_eq!(
        found.retention_handle,
        handoff::candidate_operation(predecessor)
    );
    // The candidate is the earlier result's saved checkpoint on its admitted base.
    assert_eq!(sent[0]["params"]["base"]["hex"], json!(base));
    assert_eq!(
        sent[0]["params"]["sources"][0]["oid"]["hex"],
        json!(h.env.checkpoint)
    );
    let message = sent[0]["params"]["commit"]["message"].as_str().unwrap();
    assert!(message.contains("never started"), "{message}");
    assert!(message.contains(&earlier.to_string()), "{message}");
    // The receipt names the inherited result, its attempt and the candidate.
    let receipt = sqlx::query(
        "SELECT task_id,outcome,inherited_attempt_id,inherited_report_id,candidate_operation_id,owner_operation_id
           FROM handoff_nonstart_receipts WHERE predecessor_id=$1",
    )
    .bind(predecessor)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(receipt.get::<Uuid, _>("task_id"), task);
    assert_eq!(receipt.get::<String, _>("outcome"), "inherited");
    assert_eq!(
        receipt.get::<Option<Uuid>, _>("inherited_attempt_id"),
        Some(earlier)
    );
    assert_eq!(
        receipt.get::<Option<Uuid>, _>("inherited_report_id"),
        Some(h.env.report.report_id)
    );
    assert_eq!(
        receipt.get::<Option<Uuid>, _>("candidate_operation_id"),
        Some(found.retention_handle)
    );
    assert_eq!(receipt.get::<Option<Uuid>, _>("owner_operation_id"), None);
    let row = sqlx::query("SELECT candidate_oid FROM attempt_handoffs WHERE attempt_id=$1")
        .bind(predecessor)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        row.get::<Option<String>, _>("candidate_oid"),
        Some(candidate)
    );
    assert_eq!(refusal(&pool, task).await, None, "no hold");
    let notes = comments(&h).await;
    assert_eq!(notes.len(), 1);
    let author = serde_json::to_value(&notes[0].author).unwrap();
    assert_eq!(author["attempt_id"], json!(earlier), "{author}");
    let body = notes[0].body.as_deref().unwrap();
    assert!(body.contains("never started"), "{body}");
    // Something is inherited, so the owner settlement does not apply.
    assert!(
        !handoff::settle_nonstart(&h.env.f.state, task, predecessor, Uuid::new_v4())
            .await
            .unwrap()
    );
}

/// Without an earlier result the successor is held with a concrete recovery
/// action; the owner retry records the settlement and the successor then starts
/// from the never-started predecessor's retained source.
#[tokio::test]
async fn never_started_predecessor_without_earlier_result_is_settled_by_owner_retry() {
    let h = handed(None).await;
    let pool = h.env.f.db.pool().await;
    let earlier = h.env.report.binding.attempt_id;
    // A task whose only attempt is the never-started predecessor.
    let task = Uuid::new_v4();
    let predecessor = never_started(&pool, earlier, task, h.env.f.node.node_id).await;
    let calls = silent_git(&h.socket);
    let replacement = replacement_of(predecessor);
    match handoff::successor_base(&h.env.f.state, task, &replacement).await {
        Err(aq_server::error::AppError::Conflict(reason)) => assert!(
            reason.starts_with("offer_refused handoff_candidate_not_ready"),
            "{reason}"
        ),
        Err(error) => panic!("{error:?}"),
        Ok(_) => panic!("nothing to inherit: the successor is held"),
    }
    let held = refusal(&pool, task).await.expect("the hold is recorded");
    assert_eq!(held["reason"], "predecessor_not_started", "{held}");
    assert_eq!(held["predecessor"], json!(predecessor), "{held}");
    assert_eq!(held["service"], "project owner", "{held}");
    let action = held["action"].as_str().unwrap();
    assert!(action.contains("task.retry"), "{action}");
    assert!(action.contains(&predecessor.to_string()), "{action}");
    let shown = serde_json::from_value::<aq_role_settings::refusals::OfferRefusal>(held)
        .unwrap()
        .shown(1);
    assert_eq!(shown["blocker_owner"], "project_owner", "{shown}");
    assert_eq!(shown["wake_condition"], "owner_retry_authorized", "{shown}");
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        !handoff::saved_work_unavailable(&mut conn, task, predecessor)
            .await
            .unwrap(),
        "the existing nonstart settlement remains available without a fresh retry"
    );
    drop(conn);

    // The owner retry's recovery (task.retry calls this for the predecessor).
    let operation = Uuid::new_v4();
    assert!(
        handoff::settle_nonstart(&h.env.f.state, task, predecessor, operation)
            .await
            .unwrap()
    );
    assert_eq!(refusal(&pool, task).await, None, "the hold is released");
    let (outcome, owner): (String, Option<Uuid>) = sqlx::query_as(
        "SELECT outcome,owner_operation_id FROM handoff_nonstart_receipts WHERE predecessor_id=$1",
    )
    .bind(predecessor)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (outcome.as_str(), owner),
        ("owner_settled", Some(operation))
    );
    // A repeated retry observes the same settlement.
    assert!(
        handoff::settle_nonstart(&h.env.f.state, task, predecessor, Uuid::new_v4())
            .await
            .unwrap()
    );
    assert!(
        handoff::successor_base(&h.env.f.state, task, &replacement)
            .await
            .unwrap()
            .is_none(),
        "settled: the successor keeps the predecessor's retained source"
    );
    assert_eq!(refusal(&pool, task).await, None);
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no aq-git I/O"
    );
}

/// A predecessor that started still owes its result: nothing is inherited and
/// the owner settlement does not apply.
#[tokio::test]
async fn started_predecessor_without_result_still_waits_for_it() {
    let h = handed(None).await;
    let pool = h.env.f.db.pool().await;
    let earlier = h.env.report.binding.attempt_id;
    let task = h.env.f.selection.lineage.task_id;
    let predecessor = never_started(&pool, earlier, task, h.env.f.node.node_id).await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(state,'{stop,kind}','\"stopped\"') WHERE attempt_id=$1")
        .bind(predecessor)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let calls = silent_git(&h.socket);
    assert!(
        handoff::successor_base(&h.env.f.state, task, &replacement_of(predecessor))
            .await
            .is_err()
    );
    let held = refusal(&pool, task).await.unwrap();
    assert_eq!(held["reason"], "predecessor_result_missing", "{held}");
    assert!(
        !handoff::settle_nonstart(&h.env.f.state, task, predecessor, Uuid::new_v4())
            .await
            .unwrap()
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}
