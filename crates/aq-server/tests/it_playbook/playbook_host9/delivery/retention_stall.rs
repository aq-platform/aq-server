//! Task 38ec75aa: dispatch kept claiming `aq.work.result_ready` events but no
//! delivery decision followed, with `playbook_capacity_exhausted` refusals
//! and a slow `DELETE FROM playbook_effects` as the only warning.
//!
//! A delivery command refused for capacity (a bridge lock or statement
//! timeout) is a rejected effect: the run takes its failure edge and ends
//! without a decision, and dispatch announces the result again. The drive's
//! pass over `playbook_effects` checked every finished effect of the
//! generation, and it held the namespace row lock that every bridge write
//! takes until it ended (1.4 to 1.6 s here at 60,200 effects, past the
//! bridge's 2 s statement timeout on production's half CPU). A decision
//! command that came to that lock meanwhile waited its 500 ms lock timeout
//! and was refused.
use super::{D, delivery};
use aq_server::playbooks::domain::Error;
use serde_json::json;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// 50,000 effects of runs the engine's history no longer holds, which every
/// pass keeps, and 10,200 finished ones: the pass deletes the 200 past the
/// newest keep_finished (10,000).
const STRANDED: i64 = 50_000;
const FINISHED: i64 = 10_200;

/// Whether a session runs `DELETE FROM playbook_effects`.
async fn deleting(pool: &sqlx::PgPool) -> bool {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND state='active' AND query LIKE 'DELETE FROM playbook_effects %')")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_queued_result_is_decided_while_retention_passes_over_an_effect_backlog() {
    let h: D = delivery(false).await;
    let pool = h.pool().await;
    let ns = &h.service.namespace;
    crate::playbook_bridge::effect_retention::seed_effect_backlog(
        &pool,
        (ns.namespace_id, ns.generation, ns.engine_namespace()),
        h.grant,
        STRANDED,
        FINISHED,
    )
    .await;
    // A stopped result is announced; its delivery run decides to hold it.
    h.activated().await;
    let (task, pending) = h.stopped(h.scope.project_id, "success");
    let input = json!({"task": task.to_string(), "result_id": pending.result_id.to_string(),
        "reason": "policy"});
    let mut hold = h.intent(&format!("hold-{}", Uuid::new_v4()), "work.hold", input);
    hold.run = h.event_run(task).await;

    // The drive's pass over playbook_effects starts first.
    let (service, runtime) = (h.service.clone(), h.runtime.clone());
    let table = crate::playbook_bridge::effect_retention::effects_table();
    let pass = tokio::spawn(async move {
        let started = Instant::now();
        let retention = aq_playbook_host::retention::Retention::default();
        let pruned = service.prune(&runtime, &retention, table).await;
        (
            pruned.map_err(|failure| failure.to_string()),
            started.elapsed(),
        )
    });
    for _ in 0..2_000 {
        if pass.is_finished() || deleting(&pool).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    // The decision command, as the engine dispatches it, is not refused for
    // capacity: on main it waited for the namespace row lock and was
    // refused with playbook_capacity_exhausted after 500 ms.
    let started = Instant::now();
    let decided = h.try_run(&hold).await;
    let waited = started.elapsed();
    assert_ne!(decided, Err(Error::Overloaded), "refused after {waited:?}");
    assert_eq!(decided.unwrap().outcome, "held");
    assert!(waited < Duration::from_millis(500), "{waited:?}");
    let decision: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT decision,reason FROM delivery_decisions WHERE result_id=$1")
            .bind(pending.result_id)
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(decision, Some(("held".into(), Some("policy".into()))));
    // The pass itself is bounded: it deletes the finished effects past the
    // newest keep_finished, well inside the bridge's statement timeout.
    let (pruned, took) = pass.await.unwrap();
    assert_eq!(pruned, Ok((FINISHED - 10_000) as u64));
    assert!(took < Duration::from_secs(2), "{took:?}");
}
