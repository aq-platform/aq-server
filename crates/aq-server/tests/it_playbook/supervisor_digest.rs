//! Long-running supervisors P6: the digest tick reads its sources from the
//! database and delivers one digest to the supervisor's inbox, grouped by
//! cause. A tick with nothing changed delivers nothing.
use aq_playbook_domain::supervisor_digest::{
    WorkerScope,
    store::{self, Tick},
};
use aq_server::{agent_access::supervisor_conversation::digest_in, test_support::TestDb};
use aq_supervisor_control::read::inbox::{Query, page};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

/// A whole minute, well after every fixture row.
const NOW: i64 = 1_800_000_000_000;
const MINUTE: i64 = 60_000;
/// The default `digest_interval_ms`.
const INTERVAL: i64 = 600_000;

/// A project whose supervisor is enabled: the project and its conversation.
async fn supervised(pool: &PgPool) -> (Uuid, Uuid) {
    let project = Uuid::new_v4();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')")
        .bind(project)
        .bind(json!({"name": "Museum"}))
        .execute(pool)
        .await
        .unwrap();
    (project, enable_supervisor(pool, Some(project)).await)
}

async fn enable_supervisor(pool: &PgPool, project: Option<Uuid>) -> Uuid {
    let mut tx = pool.begin().await.unwrap();
    // Fixture construction only: the approving owner is not a stored user.
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let conversation: Uuid = sqlx::query_scalar("UPDATE supervisor_controls c SET enabled=TRUE,profile='{}',approved_by=$2 FROM supervisor_conversation_ids i WHERE c.conversation_id=i.conversation_id AND i.project_id IS NOT DISTINCT FROM $1 RETURNING c.conversation_id")
        .bind(project)
        .bind(Uuid::new_v4())
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    conversation
}

/// What is wrong in the project: a hold, a publication refused five times
/// (the default `digest_repeat_failures`) and an operation running for 47 min.
struct Trouble {
    held: Uuid,
    refused: Uuid,
    stuck: Uuid,
    operation: Uuid,
}

async fn trouble(pool: &PgPool, project: Uuid) -> Trouble {
    let t = Trouble {
        held: Uuid::new_v4(),
        refused: Uuid::new_v4(),
        stuck: Uuid::new_v4(),
        operation: Uuid::new_v4(),
    };
    let (attempt, namespace) = (Uuid::new_v4(), Uuid::new_v4());
    let mut tx = pool.begin().await.unwrap();
    // Fixture construction only: rows stand in for the worker and the owner.
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,TRUE,'{}')")
        .bind(attempt).bind(t.held).bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(Uuid::new_v4())
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at) VALUES($1,$2,1,$3,'lineage_retry_budget_exhausted',$4,'budget exhausted',to_timestamp($5))")
        .bind(Uuid::new_v4()).bind(t.held).bind(project).bind(attempt).bind((NOW - 2 * 60 * MINUTE) as f64 / 1000.0)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest) VALUES($1,1,$2,$3,$4,$5,repeat('a',64),repeat('b',64))")
        .bind(namespace).bind(format!("delivery-{namespace}")).bind(Uuid::new_v4()).bind(project).bind(Uuid::new_v4())
        .execute(&mut *tx).await.unwrap();
    let operation = "INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms) VALUES($1,$2,1,$3,$4,$5,1,'{}',$6,$7,$8,$9)";
    for n in 0..5 {
        let at = NOW - 60 * MINUTE + n * MINUTE;
        sqlx::query(operation)
            .bind(Uuid::new_v4())
            .bind(namespace)
            .bind(format!("publish-{n}"))
            .bind("branch.publish")
            .bind(t.refused.to_string())
            .bind("refused")
            .bind(json!({"reason": "unreachable"}))
            .bind(at)
            .bind(at)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    sqlx::query(operation)
        .bind(t.operation)
        .bind(namespace)
        .bind("sync")
        .bind("main.sync")
        .bind(t.stuck.to_string())
        .bind("running")
        .bind(None::<serde_json::Value>)
        .bind(NOW - 47 * MINUTE)
        .bind(None::<i64>)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    t
}

/// The inbox mail of `conversation`: sender and body, oldest first.
async fn inbox(pool: &PgPool, conversation: Uuid) -> Vec<(serde_json::Value, String)> {
    sqlx::query_as("SELECT m.sender,m.body FROM mailbox_messages m JOIN supervisor_conversation_ids i ON m.thread_id=i.inbox_id WHERE i.conversation_id=$1 ORDER BY m.cursor")
        .bind(conversation)
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn conversation_mail(pool: &PgPool, conversation: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mailbox_messages WHERE thread_id=$1")
        .bind(conversation)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn tick(pool: &PgPool, now: i64) -> Tick {
    store::tick(
        pool,
        now,
        worker_scope(),
        false,
        Default::default(),
        async |_| Vec::new(),
        digest_in,
    )
    .await
    .unwrap()
}

fn worker_scope() -> WorkerScope<'static> {
    static PROJECTS: std::sync::LazyLock<aq_project_policy::ProjectConfig> =
        std::sync::LazyLock::new(Default::default);
    WorkerScope {
        #[cfg(feature = "project_environments")]
        boot: None,
        projects: &PROJECTS,
        offline_after_secs: 60,
    }
}

#[tokio::test]
async fn a_hold_a_repeated_failure_and_a_stuck_operation_make_one_digest_in_three_groups() {
    let db = TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (project, conversation) = supervised(&pool).await;
    let t = trouble(&pool, project).await;
    assert_eq!(
        tick(&pool, NOW).await,
        Tick {
            composed: 1,
            delivered: 1
        }
    );
    let mail = inbox(&pool, conversation).await;
    assert_eq!(mail.len(), 1);
    let (sender, body) = &mail[0];
    assert_eq!(sender, &json!({"kind":"system","component":"digest"}));
    assert!(
        body.starts_with(&format!(
            "AQ digest for project {project} at 2027-01-15T08:00:00Z: 3 findings in 3 groups"
        )),
        "{body}"
    );
    assert!(
        body.contains(&format!(
            "\n\nSteps failing repeatedly:\nbranch.publish refused: unreachable (1):\n- branch.publish for task {}: 5 failures (refused: unreachable) since 1h 0m ago, the last 56m ago.",
            t.refused
        )),
        "{body}"
    );
    assert!(
        body.contains(&format!(
            "\n\nOperations stuck running:\nmain.sync (1):\n- main.sync operation {} for task {}: running for 47m, past 15m.",
            t.operation, t.stuck
        )),
        "{body}"
    );
    assert!(
        body.contains(&format!(
            "\n\nHolds:\nlineage_retry_budget_exhausted (1):\n- task {}, attempt ",
            t.held
        )),
        "{body}"
    );
    // The digest is inbox mail: the owner's conversation is untouched.
    assert_eq!(conversation_mail(&pool, conversation).await, 0);
    let recorded: (i64, Option<Uuid>, i32) = sqlx::query_as("SELECT composed_at_ms,message_id,jsonb_array_length(findings) FROM supervisor_digests WHERE conversation_id=$1")
        .bind(conversation)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        (recorded.0, recorded.1.is_some(), recorded.2),
        (NOW, true, 3)
    );

    // Nothing changed and the interval has not passed: nothing is delivered.
    assert_eq!(tick(&pool, NOW + MINUTE).await, Tick::default());
    assert_eq!(inbox(&pool, conversation).await.len(), 1);

    // After each interval the findings are older, but still the same set.
    // Recording those compositions must not enqueue another wake.
    for now in [NOW + INTERVAL, NOW + 2 * INTERVAL] {
        assert_eq!(
            tick(&pool, now).await,
            Tick {
                composed: 1,
                delivered: 0
            }
        );
        assert_eq!(inbox(&pool, conversation).await.len(), 1);
    }
}

/// Use the same unread page and cursor that the host uses to form a wake.
/// Correlate its message with both the composition and the exported telemetry.
async fn digest_wake(
    pool: &PgPool,
    conversation: Uuid,
    now: i64,
    after: &mut i64,
) -> (String, Option<String>) {
    let (digest, message): (String, Option<Uuid>) = sqlx::query_as(
        "SELECT findings_digest,message_id FROM supervisor_digests
         WHERE conversation_id=$1 AND composed_at_ms=$2",
    )
    .bind(conversation)
    .bind(now)
    .fetch_one(pool)
    .await
    .unwrap();
    let detail: serde_json::Value = sqlx::query_scalar(
        "SELECT detail FROM supervisor_telemetry
         WHERE conversation_id=$1 AND at_ms=$2 AND kind='digest_composed'",
    )
    .bind(conversation)
    .bind(now)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        detail,
        json!({"findings_digest":digest,"message_id":message,"wake_suppressed":message.is_none()})
    );

    let mut tx = pool.begin().await.unwrap();
    let wake = page(
        &mut tx,
        Query {
            conversation,
            owner_after: 0,
            inbox_after: *after,
            thread: None,
            limit: 32,
            unread_only: true,
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(wake.messages.len(), usize::from(message.is_some()));
    *after = wake.inbox_cursor;
    let body = wake.messages.first().map(|mail| {
        assert_eq!(mail["message_id"], json!(message));
        assert_eq!(mail["created_at_ms"], json!(now));
        assert_eq!(
            mail["sender"],
            json!({"kind":"system","component":"digest"})
        );
        mail["body"].as_str().unwrap().to_owned()
    });
    (digest, body)
}

async fn acknowledge(pool: &PgPool, conversation: Uuid, sent: i64) {
    sqlx::query("INSERT INTO supervisor_inbox_receipts(message_id,disposition,acknowledged_at_ms)
        SELECT message_id,'read',$2+1 FROM supervisor_digests WHERE conversation_id=$1 AND composed_at_ms=$2")
        .bind(conversation).bind(sent).execute(pool).await.unwrap();
}

/// A saved text is in force only once it is compiled: the digest names the
/// source whose active run is of another text, to whoever compiles it.
#[tokio::test]
async fn a_source_saved_after_its_active_run_is_named_until_it_is_compiled() {
    let db = TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (project, own) = supervised(&pool).await;
    let global = enable_supervisor(&pool, None).await;
    for (id, project, text) in [
        ("delivery", None, "New policy"),
        ("checks", None, "Old policy"),
        ("triage", Some(project), "New policy"),
    ] {
        sqlx::query("INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,commands,events,capabilities,facts,revision,updated_at_ms,project_id,markdown,description_markdown) VALUES($1,'registered','aq.'||$1,'project','Policy','playbook_call','[]','[]','[]','[]',2,$2,$3,$4,$4)")
            .bind(id).bind(NOW - 5 * MINUTE).bind(project).bind(text).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO playbook_authoring_runs(source_id,source_revision,source_digest,facts_digest,record_digest,status,active,artifact_digest,artifact,created_at_ms) VALUES($1,1,$2,'','','saved',TRUE,'','{}',1)")
            .bind(id).bind(aq_playbook_authoring::source_digest("Old policy")).execute(&pool).await.unwrap();
    }
    assert_eq!(tick(&pool, NOW).await.delivered, 2);
    let body = |mail: Vec<(serde_json::Value, String)>| mail.last().unwrap().1.clone();
    let sent = body(inbox(&pool, global).await);
    let named = "playbook delivery: its text was saved 5m ago and is newer than its active run";
    assert!(sent.contains(named), "{sent}");
    assert!(sent.contains("playbook.library.compile"), "{sent}");
    assert!(!sent.contains("playbook checks"), "{sent}");
    let sent = body(inbox(&pool, own).await);
    assert!(sent.contains("playbook triage:"), "{sent}");
    assert!(!sent.contains("playbook delivery"), "{sent}");

    sqlx::query("UPDATE playbook_authoring_runs SET source_digest=$1")
        .bind(aq_playbook_authoring::source_digest("New policy"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE playbook_sources SET description_markdown='New policy'")
        .execute(&pool)
        .await
        .unwrap();
    tick(&pool, NOW + INTERVAL).await;
    let sent = body(inbox(&pool, own).await);
    assert!(!sent.contains("playbook triage:"), "{sent}");
}

#[tokio::test]
async fn global_follows_up_only_after_escalation_and_receipt() {
    use aq_stall_ladder::followthrough::{Ledger, Observation, Outcome, Policy, holds, step};
    let db = TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (project, local) = supervised(&pool).await;
    let global = enable_supervisor(&pool, None).await;
    let task = Uuid::new_v4();
    crate::common::supervisor::pending_chat(&pool, project, task).await;
    let mut obs = Observation {
        now_ms: NOW as u64,
        ..Default::default()
    };
    obs.supervised.insert(project);
    obs.transitions.push(holds::review(
        project,
        task,
        Uuid::new_v4(),
        "policy".into(),
        (NOW - 30 * MINUTE) as u64,
        "retained result".into(),
    ));
    let mut ledger = Ledger::default();
    let (mut cursor, mut local_cursor) = (0, 0);
    for i in [0, 3, 6, 12, 13, 19, 20] {
        let now = NOW + i * INTERVAL;
        obs.now_ms = now as u64;
        if i == 20 {
            obs.transitions.clear();
            obs.terminal.insert(task);
        }
        for notice in step(&mut ledger, &obs, &Policy::v1()) {
            ledger.settle(notice.id(), Outcome::Done, obs.now_ms);
        }
        sqlx::query(
            "INSERT INTO supervisor_followthrough(singleton,ledger) VALUES(true,$1)
            ON CONFLICT(singleton) DO UPDATE SET ledger=excluded.ledger",
        )
        .bind(json!(ledger))
        .execute(&pool)
        .await
        .unwrap();
        tick(&pool, now).await;
        let (_, mail) = digest_wake(&pool, global, now, &mut cursor).await;
        let body = mail.unwrap_or_default();
        assert_eq!(
            body.contains("You own escalated holds through pickup"),
            matches!(i, 6 | 13),
            "global instruction at interval {i}"
        );
        assert_eq!(
            body.contains(&task.to_string()),
            matches!(i, 6 | 13),
            "global interval {i}"
        );
        let (_, local_mail) = digest_wake(&pool, local, now, &mut local_cursor).await;
        assert!(local_mail.is_none());
        if i == 12 {
            acknowledge(&pool, global, NOW + 6 * INTERVAL).await;
        }
    }
}

#[tokio::test]
async fn project_digest_wakes_only_for_changes_across_reminder_and_retention() {
    let db = TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (project, conversation) = supervised(&pool).await;
    let global = enable_supervisor(&pool, None).await;
    let global_trouble = trouble(&pool, Uuid::new_v4()).await;
    let trouble = trouble(&pool, project).await;
    let (mut project_cursor, mut global_cursor) = (0, 0);

    assert_eq!(tick(&pool, NOW).await.delivered, 2);
    let (project_digest, first) = digest_wake(&pool, conversation, NOW, &mut project_cursor).await;
    assert!(first.unwrap().contains(&trouble.held.to_string()));
    let (global_digest, first) = digest_wake(&pool, global, NOW, &mut global_cursor).await;
    assert!(first.unwrap().contains(&global_trouble.held.to_string()));

    acknowledge(&pool, global, NOW).await;

    // At the real reminder threshold, the global control still gets its
    // reminder. Every due project composition has the same identity.
    let mut repeated_wakes = Vec::new();
    for interval in 1..=6 {
        let now = NOW + interval * INTERVAL;
        assert_eq!(tick(&pool, now).await.composed, 2);
        let (digest, wake) = digest_wake(&pool, conversation, now, &mut project_cursor).await;
        assert_eq!(digest, project_digest);
        if wake.is_some() {
            repeated_wakes.push(interval);
        }
        let (digest, wake) = digest_wake(&pool, global, now, &mut global_cursor).await;
        assert_eq!(digest, global_digest);
        assert_eq!(
            wake.is_some(),
            interval == 6,
            "global due interval {interval}"
        );
    }

    // Roll the delivery row off while retaining the newest compositions.
    sqlx::query(
        "UPDATE role_settings SET supervisor=jsonb_build_object('mail_retained_messages',2)",
    )
    .execute(&pool)
    .await
    .unwrap();
    for interval in 7..=9 {
        let now = NOW + interval * INTERVAL;
        tick(&pool, now).await;
        let (digest, wake) = digest_wake(&pool, conversation, now, &mut project_cursor).await;
        assert_eq!(digest, project_digest);
        if wake.is_some() {
            repeated_wakes.push(interval);
        }
    }
    assert!(
        repeated_wakes.is_empty(),
        "unchanged project wakes at due intervals {repeated_wakes:?}"
    );
    let retained_deliveries: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM supervisor_digests WHERE conversation_id=$1 AND message_id IS NOT NULL",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(retained_deliveries, 0);

    // Remove one finding and then the rest through the actual source tables.
    let changed = NOW + 10 * INTERVAL;
    sqlx::query("UPDATE task_holds SET cleared_at=to_timestamp($2),cleared_by='task_closed' WHERE task_id=$1")
        .bind(trouble.held)
        .bind(changed as f64 / 1000.0)
        .execute(&pool)
        .await
        .unwrap();
    tick(&pool, changed).await;
    let (digest, wake) = digest_wake(&pool, conversation, changed, &mut project_cursor).await;
    assert_ne!(digest, project_digest);
    let body = wake.unwrap();
    assert!(body.contains("2 findings in 2 groups"));
    assert!(body.contains(&trouble.stuck.to_string()));

    // Let the changed delivery roll off as well before checking the all-clear.
    for now in [changed + INTERVAL, changed + 2 * INTERVAL] {
        tick(&pool, now).await;
        assert_eq!(
            digest_wake(&pool, conversation, now, &mut project_cursor).await,
            (digest.clone(), None)
        );
    }
    sqlx::query("DELETE FROM playbook_host_operations WHERE subject_id IN ($1,$2)")
        .bind(trouble.refused.to_string())
        .bind(trouble.stuck.to_string())
        .execute(&pool)
        .await
        .unwrap();
    let clear = changed + 3 * INTERVAL;
    tick(&pool, clear).await;
    let (empty, wake) = digest_wake(&pool, conversation, clear, &mut project_cursor).await;
    assert_ne!(empty, digest);
    assert!(
        wake.unwrap()
            .contains("the last digest reported has cleared")
    );
    tick(&pool, clear + INTERVAL).await;
    let (digest, wake) =
        digest_wake(&pool, conversation, clear + INTERVAL, &mut project_cursor).await;
    assert_eq!(digest, empty);
    assert!(wake.is_none());
}

#[tokio::test]
async fn a_quiet_project_is_told_once_that_its_findings_cleared_and_then_nothing() {
    let db = TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (project, conversation) = supervised(&pool).await;
    // Nothing wrong: composed and recorded, never delivered.
    assert_eq!(
        tick(&pool, NOW).await,
        Tick {
            composed: 1,
            delivered: 0
        }
    );
    assert!(inbox(&pool, conversation).await.is_empty());
    trouble(&pool, project).await;
    assert_eq!(tick(&pool, NOW + INTERVAL).await.delivered, 1);
    // The trouble clears.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    for table in ["task_holds", "playbook_host_operations"] {
        sqlx::query(&format!("DELETE FROM {table}"))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    assert_eq!(tick(&pool, NOW + 2 * INTERVAL).await.delivered, 1);
    let mail = inbox(&pool, conversation).await;
    assert!(
        mail[1]
            .1
            .ends_with("no findings. What the last digest reported has cleared."),
        "{}",
        mail[1].1
    );
    // Unchanged and quiet: composed, not delivered.
    assert_eq!(
        tick(&pool, NOW + 3 * INTERVAL).await,
        Tick {
            composed: 1,
            delivered: 0
        }
    );
    assert_eq!(inbox(&pool, conversation).await.len(), 2);
}

#[tokio::test]
async fn museum_optional_smoke_red_is_in_the_first_digest() {
    let db = TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (project, conversation) = supervised(&pool).await;
    let task = Uuid::new_v4();
    use aq_delivery::{
        ChecksState,
        default_branch_checks::{HeadChecks, record},
    };
    sqlx::query("INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,pull_request,target,target_ref,expected_head_sha,merge_sha,observed_at_ms) VALUES($1,$2,$3,1,'{}','refs/heads/main',repeat('c',40),repeat('b',40),$4)")
        .bind(Uuid::new_v4()).bind(project).bind(task).bind(NOW - 25 * MINUTE)
        .execute(&pool).await.unwrap();
    for (head, state, at, failing) in [
        (
            "a".repeat(40),
            ChecksState::Passed,
            NOW - 30 * MINUTE,
            vec![],
        ),
        (
            "b".repeat(40),
            ChecksState::Failed,
            NOW - 25 * MINUTE,
            vec!["smoke".to_owned()],
        ),
    ] {
        record(
            &pool,
            project,
            &HeadChecks {
                head,
                state,
                failing,
            },
            at,
        )
        .await
        .unwrap();
    }
    // Re-reading the same red head updates the read time, preserving when
    // it first went red and the recorded merge that introduced it.
    let red = HeadChecks {
        head: "b".repeat(40),
        state: ChecksState::Failed,
        failing: vec!["smoke".into()],
    };
    record(&pool, project, &red, NOW - MINUTE).await.unwrap();
    let observed: (i64, Option<i64>, Option<Uuid>) = sqlx::query_as(
        "SELECT observed_at_ms,red_since_ms,merged_by_task FROM default_branch_checks WHERE project_id=$1 AND head=$2")
        .bind(project).bind(&red.head).fetch_one(&pool).await.unwrap();
    assert_eq!(
        observed,
        (NOW - MINUTE, Some(NOW - 25 * MINUTE), Some(task))
    );
    assert_eq!(tick(&pool, NOW).await.delivered, 1);
    let mail = inbox(&pool, conversation).await;
    assert_eq!(mail.len(), 1);
    let body = &mail[0].1;
    assert!(body.contains("default branch red since"), "{body}");
    assert!(body.contains("failing checks: smoke"), "{body}");
    assert!(
        body.contains(&format!("since merge {} (task {task})", "b".repeat(40))),
        "{body}"
    );
    assert!(
        body.contains(&format!("last green head {}", "a".repeat(40))),
        "{body}"
    );
    assert_eq!(conversation_mail(&pool, conversation).await, 0);
}

#[tokio::test]
async fn default_branch_observations_roll_per_project_under_mail_retention() {
    use aq_delivery::{
        ChecksState,
        default_branch_checks::{HeadChecks, record},
    };
    let db = TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    sqlx::query(
        "UPDATE role_settings SET supervisor=Jsonb_build_object('mail_retained_messages',2)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let project = Uuid::new_v4();
    let other = Uuid::new_v4();
    let mut read = HeadChecks {
        head: "a".repeat(40),
        state: ChecksState::Pending,
        failing: vec![],
    };
    record(&pool, other, &read, NOW - 10).await.unwrap();
    for (n, head) in ["a", "b", "c"].into_iter().enumerate() {
        read.head = head.repeat(40);
        record(&pool, project, &read, NOW + n as i64).await.unwrap();
    }
    let retained: Vec<String> = sqlx::query_scalar(
        "SELECT head FROM default_branch_checks WHERE project_id=$1 ORDER BY observed_at_ms",
    )
    .bind(project)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(retained, ["b".repeat(40), "c".repeat(40)]);
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM default_branch_checks WHERE project_id=$1")
            .bind(other)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 1);
    read.state = ChecksState::Passed;
    record(&pool, project, &read, NOW + 3).await.unwrap();
    let state: (String, Option<i64>) = sqlx::query_as(
        "SELECT state,red_since_ms FROM default_branch_checks WHERE project_id=$1 AND head=$2",
    )
    .bind(project)
    .bind(&read.head)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, ("green".into(), None));
}

#[tokio::test]
async fn scheduling_observations_keep_poll_units_and_distinct_task_ids_in_one_minute() {
    let db = TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let tasks = [Uuid::from_u128(41), Uuid::from_u128(42)];
    for (at, reason, count) in [
        (NOW - MINUTE, "old_reason", 99_i64),
        (NOW, "zero_available_slots", 37),
        (NOW, "project_node_ineligible", 4),
        (NOW, "dropped_observation", 100),
    ] {
        sqlx::query(
            "INSERT INTO performance_scheduling_minute(minute_ms,reason,count) VALUES($1,$2,$3)",
        )
        .bind(at)
        .bind(reason)
        .bind(count)
        .execute(&pool)
        .await
        .unwrap();
    }
    for (task, count, first, last) in [
        (tasks[0], 2, NOW - 3 * MINUTE, NOW + 1),
        (tasks[1], 1, NOW + 2, NOW + 2),
        (Uuid::nil(), 1, NOW + 3, NOW + 3),
        (Uuid::new_v4(), 5, NOW - 3 * MINUTE, NOW - MINUTE),
    ] {
        sqlx::query("INSERT INTO performance_scheduling_decisions(task_id,reason,cause,count,first_seen_at_ms,last_seen_at_ms) VALUES($1,'project_node_ineligible','',$2,$3,$4)")
            .bind(task).bind(count).bind(first).bind(last).execute(&pool).await.unwrap();
    }
    let sources = store::gather(&pool, NOW + 10, &Default::default(), worker_scope())
        .await
        .unwrap();
    assert_eq!(
        sources.waiting,
        vec![
            ("project_node_ineligible".into(), 4, tasks.to_vec()),
            ("zero_available_slots".into(), 37, vec![]),
        ]
    );
}

#[tokio::test]
async fn a_project_digest_leaves_out_other_projects_and_fleet_capacity() {
    let db = TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (project, conversation) = supervised(&pool).await;
    let (other, other_conversation) = supervised(&pool).await;
    let t = trouble(&pool, other).await;
    // 40 sampled minutes of 3 free slots and 9 ready tasks, all belonging
    // to the other project. The digest reads the last 32 minutes.
    sqlx::query("INSERT INTO performance_fleet_minutes(minute_ms,observed_at_ms,inventory_complete,ready_count,ready_accuracy,ready_by_project) SELECT m,m,true,9,'exact',jsonb_build_object($2::text,0,$3::text,9) FROM generate_series($1-40*60000,$1,60000) m")
        .bind(NOW).bind(project).bind(other).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO performance_machine_minutes(minute_ms,machine_id,label,state,enabled_slots,occupied_slots,free_slots,enabled_occupied_slots) SELECT minute_ms,'m1','m1','online',4,1,3,1 FROM performance_fleet_minutes")
        .execute(&pool).await.unwrap();
    tick(&pool, NOW).await;
    let mail = inbox(&pool, conversation).await;
    assert!(mail.is_empty(), "{mail:?}");
    // Findings from the other project still reach its own supervisor.
    let findings: serde_json::Value =
        sqlx::query_scalar("SELECT findings FROM supervisor_digests WHERE conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(findings, json!([]));
    let other_mail = inbox(&pool, other_conversation).await;
    assert_eq!(other_mail.len(), 1);
    for task in [t.held, t.refused, t.stuck] {
        assert!(
            other_mail[0].1.contains(&task.to_string()),
            "{other_mail:?}"
        );
    }
}

#[tokio::test]
async fn actor_activity_and_current_delivery_attempt_drive_the_digest() {
    let db = TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (project, conversation) = supervised(&pool).await;
    let t = trouble(&pool, project).await;
    let (actor, session): (Uuid, Uuid) = sqlx::query_as(
        "SELECT actor_id,session_id FROM supervisor_controls WHERE conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_ne!(actor, session);
    sqlx::query("INSERT INTO command_audit(audit_id,recorded_at_ms,caller_kind,caller_id,command,decision,request_id)
        VALUES($1,$2,'supervisor',$3,'task.list','allow',$1)")
        .bind(Uuid::new_v4()).bind(NOW - 1).bind(actor).execute(&pool).await.unwrap();
    let old = Uuid::new_v4();
    let current = Uuid::new_v4();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    for attempt in [old, current] {
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state)
            VALUES($1,$2,$3,$4,$5,$6,'{}')")
            .bind(attempt).bind(t.refused).bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(Uuid::new_v4())
            .bind(attempt == current).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    // Reclaiming the same task cannot make old failures current. Unknown
    // or absent provenance must never hide otherwise actionable failures.
    for (attempt, visible) in [
        (json!(old), false),
        (json!(current), true),
        (json!("unknown"), true),
        (json!(null), true),
    ] {
        sqlx::query("UPDATE playbook_host_operations SET request=$1 WHERE subject_id=$2")
            .bind(json!({"result_ready":{"attempt_id":attempt}}))
            .bind(t.refused.to_string())
            .execute(&pool)
            .await
            .unwrap();
        let sources = store::gather(&pool, NOW, &Default::default(), worker_scope())
            .await
            .unwrap();
        let supervisor = sources
            .supervisors
            .iter()
            .find(|s| s.conversation == conversation)
            .unwrap();
        assert_eq!(supervisor.last_command_ms, Some(NOW - 1));
        assert_eq!(
            sources
                .failures
                .iter()
                .any(|f| f.subject == t.refused.to_string()),
            visible,
            "{attempt}"
        );
    }
}

/// Self-repair plan R25: the standing health check reads its rows from the
/// database, and the same findings reach the digests.
#[tokio::test]
async fn the_standing_health_check_reads_each_item_and_names_what_clears_it() {
    use aq_playbook_domain::supervisor_digest::health;
    const HOUR: i64 = 60 * MINUTE;
    const GIB: i64 = 1 << 30;
    let db = TestDb::create().await;
    let _store = db.store().await;
    let pool = db.pool().await;
    let (project, conversation) = supervised(&pool).await;
    let global = enable_supervisor(&pool, None).await;
    let (node, platform) = (Uuid::new_v4(), Uuid::new_v4());
    let [lost, silent, cancelled, turnless, finishing, expired, asked] =
        [(); 7].map(|()| Uuid::new_v4());
    let (old, head) = ("a".repeat(40), "b".repeat(40));
    let mut tx = pool.begin().await.unwrap();
    // Fixture construction only: rows stand in for workers, runs and the owner.
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();

    // Builds: the worker and the server both run a commit main left two days ago.
    sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at,last_seen_at) VALUES($1,'desk-1',$1::text,$2,1,now(),to_timestamp($3::double precision/1000))")
        .bind(node).bind(format!("0.5.1+{old}")).bind(NOW)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO server_operations(operation_id,kind,reason,requested_by,requested_via,requested_at_ms,deadline_ms,boot_id,state,commit_sha,finished_at_ms) VALUES($1,'deploy','ship',$1,'owner',1,2,$1,'succeeded',$2,3)")
        .bind(Uuid::new_v4()).bind(&old)
        .execute(&mut *tx).await.unwrap();
    for (commit, seen) in [(&old, NOW - 48 * HOUR), (&head, NOW - HOUR)] {
        sqlx::query("INSERT INTO default_branch_checks(project_id,head,observed_at_ms,state,failing) VALUES($1,$2,$3,'green','[]')")
            .bind(platform).bind(commit).bind(seen)
            .execute(&mut *tx).await.unwrap();
    }

    // A slot held for two hours, and both disks under 64 GiB.
    let report = json!({
        "disk_free_bytes": 50 * GIB, "machine": {"key": "desk"},
        "slot_availability": {"observed_at_ms": NOW, "unavailable": [
            {"slot": 4, "code": "result_source_retention_failed", "since_ms": NOW - 2 * HOUR,
             "identity": {"status": "known", "attempt_id": lost}},
            {"slot": 5, "code": "finishing_attempt", "since_ms": NOW - MINUTE, "identity": {"status": "unknown"}}]}
    });
    sqlx::query("INSERT INTO node_machine_reports(node_id,report,received_at_ms) VALUES($1,$2,$3)")
        .bind(node)
        .bind(report)
        .bind(NOW)
        .execute(&mut *tx)
        .await
        .unwrap();
    // Malformed reports of other workers are skipped and hide nothing.
    for report in [
        json!({"disk_free_bytes": "low", "slot_availability": {"observed_at_ms": NOW, "unavailable": "none"}}),
        json!({"disk_free_bytes": null, "slot_availability": {"observed_at_ms": NOW, "unavailable": [
            {"slot": "one", "code": "held", "since_ms": 1}, {"slot": 1, "since_ms": 1}, 7]}}),
    ] {
        let node = Uuid::new_v4();
        sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at) VALUES($1,$1::text,$1::text,'0.5.1',1,now())")
            .bind(node)
            .execute(&mut *tx).await.unwrap();
        sqlx::query(
            "INSERT INTO node_machine_reports(node_id,report,received_at_ms) VALUES($1,$2,$3)",
        )
        .bind(node)
        .bind(report)
        .bind(NOW)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO node_storage_reports(subject,used_bps,report,observed_at_ms) VALUES('central',9000,$1,$2)")
        .bind(json!({"disk_free_bytes": 40 * GIB})).bind(NOW)
        .execute(&mut *tx).await.unwrap();

    // Six started runs settled after their stop. Only two lost something:
    // one gave up unpushed work, one had a turn and sent no result report.
    // A cancelled run owes no report, a run without a turn had no work, a
    // run that still holds its task may still report, and a run its execution
    // deadline ended has the typed result `deadline_expired` (task 40cab3fa).
    for (attempt, disposition, turns) in [
        (lost, "unpushed_work_not_retained", None),
        (silent, "no_source", Some(3)),
        (cancelled, "no_source", Some(3)),
        (turnless, "unpushed_work_not_retained", Some(0)),
        (finishing, "worker_report_pending", Some(3)),
        (expired, "task_branch_pushed", Some(3)),
    ] {
        let task = Uuid::new_v4();
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,$6,'{}')")
            .bind(attempt).bind(task).bind(node).bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(attempt == finishing)
            .execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO profiled_launches(attempt_id,decision_id,source_observation_id,launch_binding,launch_manifest,manifest_digest,execution_spec,execution_spec_digest,graph_task_observation,source_binding,offer_expires_at_ms) VALUES($1,$2,$2,'{}','{}',repeat('a',64),$3,repeat('b',64),'{}','{}',1)")
            .bind(attempt).bind(Uuid::new_v4()).bind(json!({"lifecycle": {"project_id": project}}))
            .execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO profiled_started_receipts(attempt_id,node_id,operation_id,request_bytes,request_digest,receipt_bytes,before_record_revision) VALUES($1,$2,$3,'{}',encode(sha256('{}'),'hex'),'{}',1)")
            .bind(attempt).bind(node).bind(Uuid::new_v4())
            .execute(&mut *tx).await.unwrap();
        if let Some(turns) = turns {
            sqlx::query("INSERT INTO profiled_stopped_receipts(attempt_id,node_id,operation_id,request_bytes,request_digest,proof_bytes,proof_digest,receipt_bytes,before_record_revision,before_grant_revision) VALUES($1,$2,$3,$4,encode(sha256($4),'hex'),'{}',encode(sha256('{}'),'hex'),'{}',1,1)")
                .bind(attempt).bind(node).bind(Uuid::new_v4()).bind(json!({"agent_turns": turns}).to_string().into_bytes())
                .execute(&mut *tx).await.unwrap();
        }
        sqlx::query("INSERT INTO stopped_attempt_settlements(attempt_id,task_id,trigger,source_disposition,evidence,recorded_at_ms,updated_at_ms) VALUES($1,$2,'slot_freed',$3,'{}',$4,$4)")
            .bind(attempt).bind(task).bind(disposition).bind(NOW - 30 * MINUTE)
            .execute(&mut *tx).await.unwrap();
        if attempt == expired {
            sqlx::query("INSERT INTO deadline_expired_settlements(attempt_id,task_id,deadline_ms,stopped_at_ms,source_disposition,report,recorded_at_ms,updated_at_ms) VALUES($1,$2,$3,$3,$4,'{\"outcome\":\"deadline_expired\"}',$3,$3)")
                .bind(attempt).bind(task).bind(NOW - 30 * MINUTE).bind(disposition)
                .execute(&mut *tx).await.unwrap();
        }
    }
    sqlx::query("INSERT INTO profiled_cancellations(attempt_id,cancellation_id,binding,reason,authority_revision,recorded_at_ms) VALUES($1,$2,$3,'owner',1,1)")
        .bind(cancelled).bind(Uuid::new_v4()).bind(json!({"attempt_id": cancelled}))
        .execute(&mut *tx).await.unwrap();

    // A question asked three hours ago by a task AQ completed an hour ago.
    let question = Uuid::new_v4();
    sqlx::query("INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,project_id,workspace_id,task_id,session,attempt_generation,question,question_digest,subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms) VALUES($1,$2,$2,$3,$4,$2,$5,'{}',1,'Which one?','d','1',1,'pending',$6,$2,$7)")
        .bind(question).bind(Uuid::new_v4()).bind(node).bind(project).bind(asked).bind(NOW + HOUR).bind(NOW - 3 * HOUR)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO profiled_auto_settlements(report_id,attempt_id,policy_actor,disposition,evidence,created_at_ms,updated_at_ms,operation_id,workspace_id,task_id,expected_version,expected_content_revision,payload_bytes,receipt) VALUES($1,$1,'aq.settlement.default-policy@1','confirmed','{}',$3,$3,$1,$1,$2,1,1,'{}','{}')")
        .bind(Uuid::new_v4()).bind(asked).bind(NOW - HOUR)
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();

    // The one read.
    let limits = aq_role_settings::supervisor::SupervisorLimits::default();
    let mut conn = pool.acquire().await.unwrap();
    let found = health::read(&mut conn, NOW, &limits, NOW - MINUTE)
        .await
        .unwrap();
    drop(conn);
    let mut causes: Vec<(&str, &str)> = found
        .iter()
        .map(|f| (f.cause.as_str(), f.subject.as_str()))
        .collect();
    causes.sort();
    let (lost_id, silent_id, question_id, slot) = (
        lost.to_string(),
        silent.to_string(),
        question.to_string(),
        format!("{node}/4"),
    );
    assert_eq!(
        causes,
        [
            ("build behind main", "the server"),
            ("build behind main", "worker desk-1"),
            ("disk space low", "central"),
            ("disk space low", "machine desk"),
            ("question pending on a closed task", question_id.as_str()),
            ("run ended with no result report", silent_id.as_str()),
            ("slot held", slot.as_str()),
            ("unpushed work not retained", lost_id.as_str()),
        ],
        "{found:#?}"
    );
    let detail = |cause: &str, subject: &str| {
        &found
            .iter()
            .find(|f| f.cause == cause && f.subject == subject)
            .unwrap()
            .detail
    };
    assert!(detail("build behind main", "worker desk-1").contains("main has been ahead of it for 2d 0h (now at bbbbbbbbbbbb). Roll the node to main with worker.rollout.start"), "{found:#?}");
    assert!(
        detail("slot held", &slot).contains(&format!(
            "held as result_source_retention_failed for attempt {lost} for 2h 0m"
        )),
        "{found:#?}"
    );
    assert!(
        detail("disk space low", "central")
            .contains("AQ orders no reclaim while reclaim_interval_ms is 0"),
        "{found:#?}"
    );

    // Every digest checks it: the project's own items go to its supervisor,
    // the fleet's to the global one.
    tick(&pool, NOW).await;
    let body = &inbox(&pool, conversation).await[0].1;
    assert!(body.contains("\n\nStanding health checks:\n"), "{body}");
    assert!(
        body.contains(&format!("question {question} of task {asked}")),
        "{body}"
    );
    assert!(
        body.contains("unpushed work not retained (1):")
            && body.contains("run ended with no result report (1):"),
        "{body}"
    );
    assert!(!body.contains("build behind main"), "{body}");
    let body = &inbox(&pool, global).await[0].1;
    assert!(
        body.contains("build behind main (2):")
            && body.contains("slot held (1):")
            && body.contains("disk space low (2):"),
        "{body}"
    );
    assert!(
        !body.contains("question pending on a closed task"),
        "{body}"
    );
}
