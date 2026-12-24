//! Stall-and-recovery drill (task b2aab501), the automated half of
//! `docs/operations/stall-recovery-drill.md`. One disposable project has two
//! tasks: B waits on A (a Graph `blocks` edge). The synthetic worker starts an
//! attempt on A and stops it without a result, so A's stopped claim stalls B.
//!
//! From there only the server's own owners act, through the functions their
//! deployed loops call: the offer poll's recovery tracking, `check_attempt_recovery`
//! (housekeeping), `stopped_settlement::Sweep` (its own loop) and
//! `stall::followthrough::sweep` (the stall detector). The finding's next action
//! for a stopped claim is the notified supervisor's: it replaces the settled
//! attempt with `task.retry`, as a supervisor session. Nothing settles or
//! abandons the attempt by hand. The drill then reads its three receipts from
//! durable rows:
//!
//! 1. the stall finding for A's stopped attempt (`supervisor_followthrough`);
//! 2. the recovery receipt: the supervisor notice operation for
//!    `settle_stopped_effects`, its recovery-manager pair
//!    (`task_attempt_recovery.owner`/`action` = `aq_server`/`settle_stopped_effects`)
//!    and the settlement row (`stopped_attempt_settlements`);
//! 3. the Started receipt of A's replacement (`profiled_started_receipts`).
//!
//! It also checks that it touched no other project, task, worker or setting.
use super::*;
use aq_server::{
    profiled_execution::{expiry::check_attempt_recovery, stopped_settlement},
    stall::followthrough,
};
use serde_json::json;
use std::sync::{Arc, atomic::AtomicI64};

const MINUTE: i64 = 60_000;

/// Everything outside the drill's own rows that it must leave unchanged.
async fn untouched(pool: &sqlx::PgPool) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
           'bindings',(SELECT jsonb_agg(to_jsonb(b) ORDER BY project_id) FROM project_execution_bindings b),
           'workers',(SELECT jsonb_agg(to_jsonb(w) ORDER BY kind,id) FROM worker_settings w),
           'stall_settings',(SELECT jsonb_agg(to_jsonb(s)) FROM stall_settings s),
           'settings_journal',(SELECT count(*) FROM settings_journal),
           'supervisors',(SELECT jsonb_agg(jsonb_build_object('conversation_id',conversation_id,'enabled',enabled)
                ORDER BY conversation_id) FROM supervisor_controls),
           'nodes',(SELECT jsonb_agg(id ORDER BY id) FROM nodes))",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Replaces the case's clock with one the drill moves by hand, starting at `at`.
fn drill_clock(c: &mut Case, at: i64) -> Arc<AtomicI64> {
    let clock = Arc::new(AtomicI64::new(at));
    let now = clock.clone();
    c.env.env.state.clock = Arc::new(move || {
        chrono::DateTime::from_timestamp_millis(now.load(Ordering::SeqCst)).unwrap()
    });
    clock
}

async fn attempt_task(pool: &sqlx::PgPool, attempt: Uuid) -> Uuid {
    sqlx::query_scalar("SELECT task_id FROM execution_attempts WHERE attempt_id=$1")
        .bind(attempt)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn finding_for(pool: &sqlx::PgPool, task: Uuid) -> Value {
    let findings: Option<Value> = sqlx::query_scalar(
        "SELECT ledger->'findings' FROM supervisor_followthrough WHERE singleton",
    )
    .fetch_optional(pool)
    .await
    .unwrap()
    .flatten();
    let findings = findings.unwrap_or(json!({}));
    let mut on_task = findings
        .as_object()
        .unwrap()
        .values()
        .filter(|f| f["cause"]["task"] == json!(task))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(on_task.len(), 1, "one finding for task {task}: {findings}");
    on_task.remove(0)
}

#[tokio::test]
async fn stalled_dependency_yields_finding_recovery_and_started_receipts() {
    let mut c = setup().await;
    let (pool, project) = (c.env.env.pool.clone(), c.env.lineage.project_id);
    let (a, b) = (c.env.lineage.task_id, c.second_task);
    c.dependents.lock().unwrap().push(b);

    // The synthetic worker starts A on slot 1 and stops it without a result.
    let stopped = super::stopped_settlement::stopped(&mut c).await;
    let first = stopped.binding.attempt_id;
    // The preparation fixture installs its own frozen clock; the drill's clock
    // takes over from it, so the deployed windows can be crossed.
    let t0 = (c.env.env.state.clock)().timestamp_millis();
    let clock = drill_clock(&mut c, t0);
    // The installation's supervisor, which the stall detector reports to.
    let supervisor =
        crate::common::supervisor::session_token(&pool, None, (t0 + 31 * MINUTE) as u64).await;
    assert_eq!(attempt_task(&pool, first).await, a);
    let before = untouched(&pool).await;

    // Its next poll (slot 2) is offered nothing: A is held by the stopped
    // attempt's unknown effects and B waits on A. The poll records A's
    // recovery, which names the server as its owner.
    super::super::holds::nothing_offered(&c).await;
    let state = c.env.env.state.clone();
    check_attempt_recovery(&state).await.unwrap();
    let pair: (String, String, String) = sqlx::query_as(
        "SELECT owner,action,blocker FROM task_attempt_recovery WHERE attempt_id=$1 AND task_id=$2",
    )
    .bind(first)
    .bind(a)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        pair,
        (
            "aq_server".into(),
            "settle_stopped_effects".into(),
            "replacement_effects_unreconciled".into()
        )
    );
    let notice: Uuid = sqlx::query_scalar(
        "SELECT o.operation_id FROM mailbox_operations o
         JOIN mailbox_messages m ON m.message_id=(o.response->>'message_id')::uuid
         WHERE o.response->>'contract'='internal-work-supervisor-notice-1'
           AND m.body LIKE '%Attempt ' || $1 || '.%' AND m.body LIKE '%Owner aq_server.%'",
    )
    .bind(first.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();

    // The worker stays away. Past the 30 minute stall window the server
    // settles the stopped attempt and the stall detector opens a finding.
    clock.store(t0 + 31 * MINUTE, Ordering::SeqCst);
    let progress = stopped_settlement::Sweep::default()
        .tick(&state)
        .await
        .unwrap();
    assert_eq!(progress.closed, 1, "{progress:?}");
    let (trigger, effects): (String, String) = sqlx::query_as(
        "SELECT trigger,effects_disposition FROM stopped_attempt_settlements WHERE attempt_id=$1 AND task_id=$2",
    )
    .bind(first)
    .bind(a)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(effects, "reconciled");
    let admin = aq_server::build_admin_router(state.clone());
    followthrough::sweep(&state, &admin).await.unwrap();
    let finding = finding_for(&pool, a).await;
    assert_eq!(finding["cause"]["project"], json!(project), "{finding}");
    assert_eq!(finding["cause"]["stage"], "attempt", "{finding}");
    assert!(
        finding["evidence"].to_string().contains(&first.to_string()),
        "the finding names the stopped attempt: {finding}"
    );
    assert_eq!(
        finding["affected"][b.to_string()]["state"],
        "waiting",
        "B waits on A: {finding}"
    );
    let finding_id: Uuid = serde_json::from_value(finding["id"].clone()).unwrap();

    // For a stopped claim the finding's next action is the supervisor's: it
    // reads the settled receipts and replaces the attempt with task.retry.
    // Nothing is settled or abandoned by hand.
    assert!(
        finding["next_action"]
            .as_str()
            .unwrap()
            .contains("Verify delivery or the existing disposition before replacing it"),
        "{finding}"
    );
    let retry = json!({"operation_id":Uuid::new_v4(),"reason":"stall-recovery drill: replace the settled stopped attempt",
        "params":{"project_id":project,"task_id":a,"expected_version":"1"}});
    let receipt =
        super::super::holds::supervisor_command(&c, &supervisor, "task.retry", &retry).await;
    assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");

    // The worker returns: its poll is offered A's replacement, and it starts.
    // Slot 1 still lists the stopped attempt's work; slot 2 polls. The
    // fixture's worker inputs (inventory, liveness, credentials, quota) are
    // fresh only near its own clock, so the case clock goes back for the
    // worker's return (synthetic, as in `holds`).
    clock.store(t0 + 1, Ordering::SeqCst);
    register(&c, 2, None).await;
    let offer = offered(&c, 2).await;
    let replacement = offer.offered.offer.binding.attempt_id;
    assert_eq!(attempt_task(&pool, replacement).await, a);
    assert_ne!(replacement, first);
    let started = super::super::lost::running_started(&mut c, &offer).await;
    let started_operation: Uuid = sqlx::query_scalar(
        "SELECT operation_id FROM profiled_started_receipts WHERE attempt_id=$1",
    )
    .bind(replacement)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(started_operation, started.operation_id);
    assert!(!super::super::holds::holds_claim(&c, first).await);

    // The stall detector sees A picked up again and stops recovering.
    // (Starting the replacement installed the fixture's clock again.)
    drill_clock(&mut c, t0 + 32 * MINUTE);
    let state = c.env.env.state.clone();
    let admin = aq_server::build_admin_router(state.clone());
    followthrough::sweep(&state, &admin).await.unwrap();
    let verified = finding_for(&pool, a).await;
    assert_eq!(verified["id"], json!(finding_id));
    assert_ne!(verified["status"]["kind"], "recovering", "{verified}");
    assert_ne!(verified["status"]["kind"], "escalated", "{verified}");

    // Scope: only A (and its waiter B) appear in the drill's rows, and nothing
    // else changed. Graph got no new edge.
    let tasks: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT task_id FROM execution_attempts
         UNION SELECT task_id FROM task_attempt_recovery
         UNION SELECT task_id FROM stopped_attempt_settlements
         UNION SELECT task_id FROM task_holds",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(tasks, vec![a], "{tasks:?}");
    let projects: Vec<Value> = sqlx::query_scalar(
        "SELECT DISTINCT f.value#>'{cause,project}' FROM supervisor_followthrough,
           jsonb_each(ledger->'findings') f",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(projects, vec![json!(project)]);
    assert!(c.edges.lock().unwrap().is_empty());
    assert_eq!(untouched(&pool).await, before);

    // The three receipts an operator records (docs/operations/stall-recovery-drill.md).
    println!(
        "drill receipts: finding={finding_id} stopped_attempt={first} task={a} \
         recovery_operation={notice} recovery_pair=aq_server/settle_stopped_effects \
         settlement_trigger={trigger} started_attempt={replacement} \
         started_operation={started_operation} dependent={b}"
    );
}
