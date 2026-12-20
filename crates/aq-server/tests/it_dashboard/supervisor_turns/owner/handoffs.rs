use super::*;
use aq_server::stall::followthrough;
use aq_task_comments::{Author, Thread};
use sha2::{Digest, Sha256};

const PARENT: Uuid = Uuid::from_u128(0x1001);
const REQUESTER: Uuid = Uuid::from_u128(0x2001);
const CONTRACT_COMMENT: Uuid = Uuid::from_u128(0x1002);
const FIXTURE_COMMENT: Uuid = Uuid::from_u128(0x2002);

fn register_task(o: &Owner, workspace: Uuid, task: Uuid) -> Value {
    let raw = node(task, workspace, "task", 1);
    o.graph.nodes.lock().unwrap().insert(task, raw.clone());
    raw
}

/// Seed question rows as the ask transaction would, with synthetic execution
/// identities. Delivery, the supervisor approvals and receipts use live code.
async fn seed_question(o: &Owner, task: Uuid, text: &str, source: Option<Uuid>) -> (Uuid, Uuid) {
    let (attempt, worker) = (Uuid::new_v4(), Uuid::new_v4());
    sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at) VALUES($1,$2,$3,'test',1,now())")
        .bind(worker).bind(worker.to_string()).bind(Uuid::new_v4().to_string())
        .execute(&o.f.pool).await.unwrap();
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,TRUE,'{}')")
        .bind(attempt).bind(task).bind(worker).bind(Uuid::new_v4()).bind(Uuid::new_v4())
        .execute(&o.f.pool).await.unwrap();
    (
        seed_decision(o, task, attempt, worker, text, source).await,
        attempt,
    )
}

async fn seed_decision(
    o: &Owner,
    task: Uuid,
    attempt: Uuid,
    worker: Uuid,
    text: &str,
    source: Option<Uuid>,
) -> Uuid {
    let id = Uuid::new_v4();
    let mut tx = o.f.pool.begin().await.unwrap();
    sqlx::query("INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,project_id,workspace_id,task_id,session,attempt_generation,question,question_digest,subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,'{}',1,$8,'test','1',1,'pending',2000000,$9,1000000)")
        .bind(id).bind(attempt).bind(Uuid::new_v4()).bind(worker).bind(o.project).bind(o.workspace)
        .bind(task).bind(text).bind(Uuid::new_v4()).execute(&mut *tx).await.unwrap();
    if let Some(comment) = source {
        sqlx::query("INSERT INTO supervisor_technical_handoffs(decision_id,source_comment_id,next_check_ms) VALUES($1,$2,0)")
            .bind(id).bind(comment).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    id
}

fn request(transfer: Value, comment: Uuid, evidence: &str) -> String {
    let digest = hex::encode(Sha256::digest(evidence.as_bytes()));
    format!(
        "AQ technical handoff v1\n{}",
        json!({
            "transfer":transfer,"comment_id":comment,"revision":1,"sha256":digest,
        })
    )
}

async fn publish(o: &Owner, source: Thread, recipient: Thread, comment: Uuid, evidence: &str) {
    let body = format!(
        "AQ technical evidence v1\n{}",
        json!({
            "recipient":{"project_id":recipient.project_id,"task_id":recipient.task_id},
            "evidence":evidence,"sha256":hex::encode(Sha256::digest(evidence.as_bytes())),
        })
    );
    aq_task_comments::add(
        &o.f.pool,
        comment,
        source,
        &Author::Agent {
            session_id: Uuid::new_v4(),
            attempt_id: Uuid::new_v4(),
        },
        &body,
        (o.f.state.clock)(),
    )
    .await
    .unwrap();
}

async fn assert_delivered(o: &Owner, decision: Uuid, recipient: Thread, evidence: &str) -> Value {
    let (status, detail) = o
        .supervisor("GET", &format!("/api/questions/decisions/{decision}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["item"]["state"], "answered");
    let receipt = &detail["item"]["delivery"];
    assert_eq!(receipt["kind"], "technical_handoff");
    assert_eq!(receipt["project_id"], json!(recipient.project_id));
    assert_eq!(receipt["task_id"], json!(recipient.task_id));
    let (received, _) = aq_task_comments::list(&o.f.pool, recipient, None, 50)
        .await
        .unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(receipt["comment_id"], json!(received[0].comment_id));
    assert!(received[0].body.as_deref().unwrap().ends_with(evidence));
    println!("Receiving task {} receipt {}", recipient.task_id, receipt);
    receipt.clone()
}

#[tokio::test]
async fn technical_handoff_delivers_child_evidence_once_and_refuses_unrelated_task() {
    let o = project_owner().await;
    // This relay must be possible with the project supervisor alone.
    sqlx::query("UPDATE supervisor_controls c SET enabled=false FROM supervisor_conversation_ids i WHERE c.conversation_id=i.conversation_id AND i.project_id IS NULL")
        .execute(&o.f.pool).await.unwrap();
    let (child, unrelated) = (Uuid::new_v4(), Uuid::new_v4());
    let parent = register_task(&o, o.workspace, PARENT);
    let child_node = register_task(&o, o.workspace, child);
    register_task(&o, o.workspace, unrelated);
    o.graph.contexts.lock().unwrap().insert(child, json!({
        "node":child_node,"nodes":[parent],"pinned_revisions":[],"truncated":false,"omitted_relationships":{},
        "edges":[{"id":Uuid::new_v4(),"workspace_id":o.workspace,"source":PARENT,"target":child,
            "edge_type":"parent-child","source_revision":null,"target_revision":null,"version":1,
            "deleted":false,"created_at":"2026-01-01T00:00:00Z","description":null}]
    }));
    let recipient = Thread {
        project_id: o.project,
        task_id: PARENT,
    };
    let source = Thread {
        project_id: o.project,
        task_id: child,
    };
    let evidence =
        "Terminal retention contract checked at its pinned revision. Stale ownership was refused.";
    publish(&o, source, recipient, CONTRACT_COMMENT, evidence).await;
    let to_parent = |parent| {
        request(
            json!({"kind":"to_parent","parent_task_id":parent}),
            CONTRACT_COMMENT,
            evidence,
        )
    };
    let (decision, attempt) =
        seed_question(&o, child, &to_parent(PARENT), Some(CONTRACT_COMMENT)).await;
    let worker: Uuid =
        sqlx::query_scalar("SELECT node_id FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&o.f.pool)
            .await
            .unwrap();
    let duplicate = seed_decision(
        &o,
        child,
        attempt,
        worker,
        &to_parent(PARENT),
        Some(CONTRACT_COMMENT),
    )
    .await;
    let denied = seed_decision(
        &o,
        child,
        attempt,
        worker,
        &to_parent(unrelated),
        Some(CONTRACT_COMMENT),
    )
    .await;
    let mismatch = request(
        json!({"kind":"to_parent","parent_task_id":PARENT}),
        CONTRACT_COMMENT,
        "A different source digest",
    );
    let mismatched = seed_decision(
        &o,
        child,
        attempt,
        worker,
        &mismatch,
        Some(CONTRACT_COMMENT),
    )
    .await;
    let state = &o.f.state;
    let (first, concurrent) = tokio::join!(
        followthrough::sweep(state, &o.owner),
        followthrough::sweep(state, &o.owner),
    );
    first.unwrap();
    concurrent.unwrap();
    let receipt = assert_delivered(&o, decision, recipient, evidence).await;
    assert_eq!(
        assert_delivered(&o, duplicate, recipient, evidence).await,
        receipt
    );
    let mut restarted = state.clone();
    restarted.store = o.f.db.store().await;
    followthrough::sweep(
        &restarted,
        &aq_server::build_admin_router(restarted.clone()),
    )
    .await
    .unwrap();
    assert_eq!(
        assert_delivered(&o, decision, recipient, evidence).await,
        receipt
    );
    let refused: (String, Option<String>) = sqlx::query_as(
        "SELECT q.state,h.refusal FROM question_decisions q JOIN supervisor_technical_handoffs h USING(decision_id) WHERE decision_id=$1",
    ).bind(denied).fetch_one(&o.f.pool).await.unwrap();
    assert_eq!(refused, ("pending".into(), Some("unrelated_task".into())));
    let mismatch: Option<String> = sqlx::query_scalar(
        "SELECT refusal FROM supervisor_technical_handoffs WHERE decision_id=$1",
    )
    .bind(mismatched)
    .fetch_one(&o.f.pool)
    .await
    .unwrap();
    assert_eq!(mismatch.as_deref(), Some("evidence_mismatch"));
    let (comments, _) = aq_task_comments::list(
        &o.f.pool,
        Thread {
            task_id: unrelated,
            ..recipient
        },
        None,
        50,
    )
    .await
    .unwrap();
    assert!(comments.is_empty());
}

#[tokio::test]
async fn technical_handoff_wakes_on_partner_publication_and_preserves_gates_and_custody() {
    let o = owner().await;
    let workspace: Uuid = sqlx::query_scalar("SELECT (binding->>'graph_workspace_id')::uuid FROM project_execution_bindings WHERE project_id=$1")
        .bind(o.other).fetch_one(&o.f.pool).await.unwrap();
    let (partner, human_gate, custody) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    register_task(&o, workspace, partner);
    for id in [REQUESTER, human_gate, custody] {
        register_task(&o, o.workspace, id);
    }
    let recipient = Thread {
        project_id: o.project,
        task_id: REQUESTER,
    };
    let source = Thread {
        project_id: o.other,
        task_id: partner,
    };
    let fixture = "{\"version\":1,\"slots\":[{\"disposition\":\"retained\"}]}";
    let request = request(
        json!({"kind":"from_partner","partner":{"project_id":o.other,"task_id":partner}}),
        FIXTURE_COMMENT,
        fixture,
    );
    let (decision, _) = seed_question(&o, REQUESTER, &request, Some(FIXTURE_COMMENT)).await;
    let (human, _) =
        seed_question(&o, human_gate, "May I approve this product change?", None).await;
    let (_, held_attempt) = seed_question(
        &o,
        custody,
        "Source retention has not been reconciled.",
        None,
    )
    .await;
    sqlx::query("INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at) VALUES($1,$2,1,$3,'replacement_source_retention_unknown',$4,'Retained source hold',now())")
        .bind(Uuid::new_v4()).bind(custody).bind(o.project).bind(held_attempt).execute(&o.f.pool).await.unwrap();
    let next = || {
        sqlx::query_scalar::<_, Option<i64>>(
            "SELECT next_check_ms FROM supervisor_technical_handoffs WHERE decision_id=$1",
        )
        .bind(decision)
        .fetch_one(&o.f.pool)
    };
    followthrough::sweep(&o.f.state, &o.owner).await.unwrap();
    assert!(next().await.unwrap().unwrap() > (o.f.state.clock)().timestamp_millis());

    let mut listener = sqlx::postgres::PgListener::connect_with(&o.f.pool)
        .await
        .unwrap();
    listener.listen("supervisor_followthrough").await.unwrap();
    publish(&o, source, recipient, FIXTURE_COMMENT, fixture).await;
    let notify = tokio::time::timeout(std::time::Duration::from_secs(3), listener.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(notify.channel(), "supervisor_followthrough");
    assert_eq!(next().await.unwrap(), Some(0));
    // The normal supervisor listener performs delivery without a supervisor
    // prompt, an owner action, or a direct call to the relay after publication.
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let runner = tokio::spawn(followthrough::run(
        o.f.state.clone(),
        o.owner.clone(),
        shutdown,
    ));
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        while next().await.unwrap().is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("supervisor did not deliver after publication");
    stop.send(true).unwrap();
    runner.await.unwrap();
    assert_delivered(&o, decision, recipient, fixture).await;
    let (status, question) = o
        .supervisor("GET", &format!("/api/questions/decisions/{human}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{question}");
    assert_eq!(question["item"]["state"], "pending");
    let hold = aq_machine_control::holds::current(&o.f.pool, o.project, custody)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hold.reason, "replacement_source_retention_unknown");
    assert!(o.graph.posts.lock().unwrap().is_empty());
}
