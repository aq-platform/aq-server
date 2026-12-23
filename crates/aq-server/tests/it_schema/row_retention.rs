//! DEP6 uses disposable PostgreSQL, fake Graph state and caller-supplied times.
use aq_server::{
    row_retention::{self, TaskState},
    test_support::TestDb,
};
use axum::{http::StatusCode, response::IntoResponse};
use http_body_util::BodyExt;
use serde_json::json;
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;
const DAY: i64 = 86_400_000;
const START: i64 = 100 * DAY;
struct Tasks(AtomicBool);
#[async_trait::async_trait]
impl TaskState for Tasks {
    async fn node(&self, _workspace: Uuid, _task: Uuid) -> anyhow::Result<serde_json::Value> {
        let state = if self.0.load(Ordering::SeqCst) {
            "completed"
        } else {
            "active"
        };
        Ok(json!({"task_state":state,"deleted":false,"retired":false}))
    }
}
struct Env {
    _db: TestDb,
    pool: PgPool,
    node: Uuid,
    task: Uuid,
    workspace: Uuid,
    attempt: Uuid,
    tasks: Tasks,
}
impl Env {
    async fn new() -> Self {
        let db = TestDb::create().await;
        let _store = db.store().await;
        let pool = db.pool().await;
        let node = Uuid::new_v4();
        let task = Uuid::new_v4();
        let workspace = Uuid::new_v4();
        let attempt = Uuid::new_v4();
        sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at) VALUES($1,'retention','retention-hash','0.1.0',1,now())").bind(node).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,false,$6)")
            .bind(attempt).bind(task).bind(node).bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(json!({"status":"finished"})).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO agent_launch_bindings(attempt_id,node_id,binding,profile,context) VALUES($1,$2,$3,'{}','{}')")
            .bind(attempt).bind(node).bind(json!({"workspace_id":workspace})).execute(&pool).await.unwrap();
        Self {
            _db: db,
            pool,
            node,
            task,
            workspace,
            attempt,
            tasks: Tasks(AtomicBool::new(true)),
        }
    }
    async fn collect(&self, now: i64) -> row_retention::Report {
        row_retention::collect(&self.pool, &self.tasks, now, 2)
            .await
            .unwrap()
    }
    async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn observation_retention_batches_history_and_preserves_authority() {
    let e = Env::new().await;
    let lineage = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO observation_nodes(node_id,event_count,retained_bytes) VALUES($1,6,12000)",
    )
    .bind(e.node)
    .execute(&e.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO observation_call_heads(call_key,fact,owner_attempt_id,lineage_id) VALUES($1,'{}',$2,$3)").bind("a".repeat(64)).bind(e.attempt).bind(lineage).execute(&e.pool).await.unwrap();
    for seq in 1..=6i64 {
        let event = Uuid::new_v4();
        sqlx::query("INSERT INTO observation_events(event_id,node_id,sequence,lineage_id,attempt_id,recorded_at_ms,record,decision) VALUES($1,$2,$3,$4,$5,$6,'{}','{}')")
            .bind(event).bind(e.node).bind(seq).bind(lineage).bind(e.attempt).bind(if seq==6 {START+60*DAY} else {START-DAY}).execute(&e.pool).await.unwrap();
        if seq < 6 {
            sqlx::query("INSERT INTO observation_facts(event_id,call_key,fact) VALUES($1,$2,'{}')")
                .bind(event)
                .bind("a".repeat(64))
                .execute(&e.pool)
                .await
                .unwrap();
        }
    }
    let packet = Uuid::new_v4();
    sqlx::query("INSERT INTO observation_packets(node_id,message_id,body_digest,receipt) VALUES($1,$2,$3,'{\"through_sequence\":5}')").bind(e.node).bind(packet).bind("a".repeat(64)).execute(&e.pool).await.unwrap();
    sqlx::query("INSERT INTO observation_packet_retention(node_id,message_id,first_sequence,last_sequence,attempt_ids,recorded_at_ms,charged_bytes) VALUES($1,$2,1,5,$3,$4,12000)")
        .bind(e.node).bind(packet).bind(vec![e.attempt]).bind(START-DAY).execute(&e.pool).await.unwrap();
    assert_eq!(e.collect(START).await["observation_events"], 0); // starts the clock
    e.tasks.0.store(false, Ordering::SeqCst);
    assert_eq!(e.collect(START + 15 * DAY).await["observation_events"], 0); // open Graph task
    e.tasks.0.store(true, Ordering::SeqCst);
    e.collect(START + 16 * DAY).await;
    sqlx::query("UPDATE execution_attempts SET holds_task=true WHERE attempt_id=$1")
        .bind(e.attempt)
        .execute(&e.pool)
        .await
        .unwrap();
    assert_eq!(e.collect(START + 31 * DAY).await["observation_events"], 0); // unsettled attempt
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(e.attempt)
        .execute(&e.pool)
        .await
        .unwrap();
    e.collect(START + 32 * DAY).await;
    for expected in [2, 2, 1] {
        let r = e.collect(START + 47 * DAY).await;
        assert_eq!(r["observation_events"], expected);
        assert_eq!(r["observation_facts"], expected);
    }
    assert_eq!(e.count("observation_events").await, 1); // recent record
    assert_eq!(e.count("observation_packets").await, 0);
    assert_eq!(e.count("observation_call_heads").await, 1); // still referenced by remaining history
    let counters: (i64, i64) =
        sqlx::query_as("SELECT event_count,retained_bytes FROM observation_nodes WHERE node_id=$1")
            .bind(e.node)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(counters, (1, 0));
    assert_eq!(e.count("retention_closed_attempts").await, 1);
    assert!(
        sqlx::query("DELETE FROM observation_events")
            .execute(&e.pool)
            .await
            .is_err()
    ); // normal writes remain immutable
}

#[tokio::test]
async fn outbox_retention_ages_completed_fanout_in_batches() {
    let e = Env::new().await;
    let owner = Uuid::new_v4();
    let namespace = Uuid::new_v4();
    sqlx::query("INSERT INTO users(id,email,role,created_at) VALUES($1,'retention@localhost','owner',now())").bind(owner).execute(&e.pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest) VALUES($1,1,'retention',$2,$3,$4,$5,$5)")
        .bind(namespace).bind(e.workspace).bind(Uuid::new_v4()).bind(owner).bind("a".repeat(64)).execute(&e.pool).await.unwrap();
    for i in 0..7 {
        sqlx::query("INSERT INTO playbook_outbox(namespace_id,generation,producer,epoch,event_id,event_digest,sealed_version,key_id,nonce,ciphertext,created_at_ms,status,fanout_complete) VALUES($1,1,'aq.host.bridge@1',0,$2,$3,1,'retention',$4,$5,$6,$7,$8)")
            .bind(namespace).bind(Uuid::new_v4()).bind("a".repeat(64)).bind(vec![0u8;12]).bind(vec![0u8;16]).bind(START-20*DAY)
            .bind(if i==5 {"pending"} else {"engine_accepted"}).bind(i!=6).execute(&e.pool).await.unwrap();
    }
    // Metadata is bounded too: three passes observe all five completed rows.
    for _ in 0..3 {
        assert_eq!(e.collect(START).await["playbook_outbox"], 0);
    }
    for expected in [2, 2, 1] {
        assert_eq!(
            e.collect(START + 8 * DAY).await["playbook_outbox"],
            expected
        );
    }
    assert_eq!(e.count("playbook_outbox").await, 2); // pending and unfinished fanout
}

#[tokio::test]
async fn mailbox_retention_keeps_unread_fresh_and_open_task_mail() {
    let e = Env::new().await;
    sqlx::query("INSERT INTO mailbox_heads(mailbox_key) VALUES('retention')")
        .execute(&e.pool)
        .await
        .unwrap();
    for i in 1..=7i64 {
        let message = Uuid::new_v4();
        sqlx::query("INSERT INTO mailbox_messages(message_id,mailbox_key,cursor,thread_id,sender,recipient,payload_digest,body,created_at_ms) VALUES($1,'retention',$2,$3,'{}',$4,'digest','body',$5)")
            .bind(message).bind(i).bind(Uuid::new_v4()).bind(json!({"kind":"task","workspace_id":e.workspace,"task_id":e.task}))
            .bind(if i==7 {START+60*DAY} else {START-DAY}).execute(&e.pool).await.unwrap();
        if i != 6 {
            sqlx::query("INSERT INTO mailbox_receipts(message_id,attempt_id,disposition,acknowledged_at_ms) VALUES($1,$2,'read',$3)")
            .bind(message).bind(e.attempt).bind(if i==7 {START+60*DAY} else {START-DAY}).execute(&e.pool).await.unwrap();
        }
    }
    e.collect(START).await;
    e.tasks.0.store(false, Ordering::SeqCst);
    assert_eq!(e.collect(START + 31 * DAY).await["mailbox_messages"], 0);
    e.tasks.0.store(true, Ordering::SeqCst);
    e.collect(START + 32 * DAY).await;
    for expected in [2, 2, 1] {
        assert_eq!(
            e.collect(START + 63 * DAY).await["mailbox_messages"],
            expected
        );
    }
    assert_eq!(e.count("mailbox_messages").await, 2); // unread and recent-read
    assert_eq!(e.count("mailbox_receipts").await, 1);
    assert_eq!(e.count("mailbox_heads").await, 1); // cursors never reset
}

/// The node row lock a permit-authenticated terminal relay upload takes
/// (`lock_owner` and `lock_current_node`: `nodes` FOR KEY SHARE). Production
/// waits up to its `lock_timeout`; NOWAIT gives the same refusal without a clock.
async fn relay_lock(
    pool: &PgPool,
    node: Uuid,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, (StatusCode, String)> {
    let mut tx = pool.begin().await.unwrap();
    let sql = "SELECT id FROM nodes WHERE id=$1 AND revoked_at IS NULL FOR KEY SHARE NOWAIT";
    match sqlx::query(sql).bind(node).execute(&mut *tx).await {
        Ok(_) => Ok(tx),
        Err(error) => {
            let response = aq_server::error::db(error).into_response();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            Err((
                status,
                body["error"].as_str().unwrap_or_default().to_owned(),
            ))
        }
    }
}

/// Polls until a statement waits on `blocker`'s row lock (a condition, not a delay).
async fn wait_blocked_by(
    pool: &PgPool,
    blocker: i32,
    sweep: &tokio::task::JoinHandle<anyhow::Result<row_retention::Report>>,
) {
    let sql = "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))";
    while !sqlx::query_scalar::<_, bool>(sql)
        .bind(blocker)
        .fetch_one(pool)
        .await
        .unwrap()
    {
        assert!(!sweep.is_finished(), "retention never reached the held row");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Task 0890c907-…e536: two nodes and nine running attempts upload terminal
/// output while retention removes the desktop node's observation history. A
/// sweep held `nodes` FOR UPDATE through its batch, so every upload of that
/// node was refused with 503 overloaded. Retention parks here mid-transaction
/// (in its event and then its packet phase) and all nine uploads are admitted.
#[tokio::test]
async fn observation_retention_does_not_block_terminal_relay_node_locks() {
    let e = Env::new().await;
    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at) VALUES($1,'retention-b','retention-hash-b','0.1.0',1,now())").bind(other).execute(&e.pool).await.unwrap();
    // Nine attempts: the settled one plus four running on the desktop node, four on the other.
    let mut uploads = vec![e.node];
    for node in [e.node, e.node, e.node, e.node, other, other, other, other] {
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,true,$6)")
            .bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(node).bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(json!({"status":"running"})).execute(&e.pool).await.unwrap();
        uploads.push(node);
    }
    let lineage = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO observation_nodes(node_id,event_count,retained_bytes) VALUES($1,2,12000)",
    )
    .bind(e.node)
    .execute(&e.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO observation_call_heads(call_key,fact,owner_attempt_id,lineage_id) VALUES($1,'{}',$2,$3)").bind("a".repeat(64)).bind(e.attempt).bind(lineage).execute(&e.pool).await.unwrap();
    let mut events = Vec::new();
    for seq in 1..=2i64 {
        let event = Uuid::new_v4();
        sqlx::query("INSERT INTO observation_events(event_id,node_id,sequence,lineage_id,attempt_id,recorded_at_ms,record,decision) VALUES($1,$2,$3,$4,$5,$6,'{}','{}')")
            .bind(event).bind(e.node).bind(seq).bind(lineage).bind(e.attempt).bind(START-DAY).execute(&e.pool).await.unwrap();
        sqlx::query("INSERT INTO observation_facts(event_id,call_key,fact) VALUES($1,$2,'{}')")
            .bind(event)
            .bind("a".repeat(64))
            .execute(&e.pool)
            .await
            .unwrap();
        events.push(event);
    }
    let packet = Uuid::new_v4();
    sqlx::query("INSERT INTO observation_packets(node_id,message_id,body_digest,receipt) VALUES($1,$2,$3,'{\"through_sequence\":4}')").bind(e.node).bind(packet).bind("a".repeat(64)).execute(&e.pool).await.unwrap();
    sqlx::query("INSERT INTO observation_packet_retention(node_id,message_id,first_sequence,last_sequence,attempt_ids,recorded_at_ms,charged_bytes) VALUES($1,$2,3,4,$3,$4,12000)")
        .bind(e.node).bind(packet).bind(vec![e.attempt]).bind(START-DAY).execute(&e.pool).await.unwrap();
    e.collect(START).await; // starts the settlement clock

    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect_with(e._db.options())
        .await
        .unwrap();
    // Hold the rows retention deletes next, so it parks with its node locks taken.
    let mut fact = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM observation_facts WHERE event_id=$1 FOR UPDATE")
        .bind(events[0])
        .execute(&mut *fact)
        .await
        .unwrap();
    let mut row = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM observation_packets WHERE node_id=$1 AND message_id=$2 FOR UPDATE")
        .bind(e.node)
        .bind(packet)
        .execute(&mut *row)
        .await
        .unwrap();
    let pid = "SELECT pg_backend_pid()";
    let fact_pid: i32 = sqlx::query_scalar(pid).fetch_one(&mut *fact).await.unwrap();
    let row_pid: i32 = sqlx::query_scalar(pid).fetch_one(&mut *row).await.unwrap();
    let sweep = {
        let pool = e._db.pool().await;
        tokio::spawn(async move {
            let tasks = Tasks(AtomicBool::new(true));
            row_retention::collect(&pool, &tasks, START + 15 * DAY, 2).await
        })
    };
    for (phase, blocker, held) in [("events", fact_pid, fact), ("packets", row_pid, row)] {
        wait_blocked_by(&pool, blocker, &sweep).await;
        let mut admitted = Vec::new();
        let mut refused = Vec::new();
        for node in &uploads {
            match relay_lock(&pool, *node).await {
                Ok(tx) => admitted.push(tx),
                Err(refusal) => refused.push((*node, refusal)),
            }
        }
        assert_eq!(
            refused,
            vec![],
            "relay uploads refused during {phase} retention"
        );
        assert_eq!(admitted.len(), 9);
        drop(admitted);
        held.commit().await.unwrap();
    }
    let report = sweep.await.unwrap().unwrap();
    assert_eq!(report["observation_events"], 2);
    assert_eq!(report["observation_packets"], 1);
    assert_eq!(e.count("observation_packets").await, 0);
    let counters: (i64, i64) =
        sqlx::query_as("SELECT event_count,retained_bytes FROM observation_nodes WHERE node_id=$1")
            .bind(e.node)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(counters, (0, 0));
}

#[tokio::test]
async fn discovery_advances_in_bounded_pages_and_wraps_for_new_ids() {
    let e = Env::new().await;
    // Existing discovery scopes must not cause an ever-growing history scan.
    for id in 2..=8u128 {
        let attempt = Uuid::from_u128(id);
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,false,'{\"status\":\"finished\"}')")
            .bind(attempt).bind(Uuid::from_u128(id)).bind(e.node)
            .bind(Uuid::new_v4()).bind(Uuid::new_v4()).execute(&e.pool).await.unwrap();
        sqlx::query("INSERT INTO agent_launch_bindings(attempt_id,node_id,binding,profile,context) VALUES($1,$2,$3,'{}','{}')")
            .bind(attempt).bind(e.node).bind(json!({"workspace_id":e.workspace}))
            .execute(&e.pool).await.unwrap();
    }
    for (tick, last) in [(0, 3u128), (1, 5), (2, 7)] {
        e.collect(START + tick).await;
        assert_eq!(e.count("retention_tasks").await, last as i64 - 1);
        let cursor: Option<Uuid> = sqlx::query_scalar(
            "SELECT after_id FROM retention_discovery WHERE source='agent_launch_bindings'",
        )
        .fetch_one(&e.pool)
        .await
        .unwrap();
        assert_eq!(cursor, Some(Uuid::from_u128(last)));
    }
    e.collect(START + 3).await;
    assert_eq!(e.count("retention_tasks").await, 8);
    e.collect(START + 4).await; // empty page resets the cursor
    // An insertion whose random UUID sorts behind the old cursor is picked up
    // after wrap, even though every row from the previous traversal is known.
    let earlier = Uuid::from_u128(1);
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$1,$2,$3,$4,false,'{\"status\":\"finished\"}')")
        .bind(earlier).bind(e.node).bind(Uuid::new_v4()).bind(Uuid::new_v4())
        .execute(&e.pool).await.unwrap();
    sqlx::query("INSERT INTO agent_launch_bindings(attempt_id,node_id,binding,profile,context) VALUES($1,$2,$3,'{}','{}')")
        .bind(earlier).bind(e.node).bind(json!({"workspace_id":e.workspace}))
        .execute(&e.pool).await.unwrap();
    e.collect(START + 5).await;
    assert_eq!(
        e.count("retention_tasks").await,
        9,
        "wrapped page discovers earlier IDs"
    );
}
