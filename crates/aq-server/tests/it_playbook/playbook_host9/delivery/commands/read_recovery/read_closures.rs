//! Task 171e1ace. In production (312c8c59, PR #1149, green and clean) about
//! thirteen delivery event runs were cancelled at their `read` step in fifteen
//! minutes after the result's queue hold was withdrawn, each silently, and
//! `result.publication.show` kept `delivery_decision: null` until a supervisor
//! enqueued the pull request by hand.
//!
//! Real here, as in the parent module: the driver's quanta and its delivery
//! recovery, the engine on protected PostgreSQL, the host's `work.read` and
//! `branch.publish`, the retained-publication fence and the held-result
//! recheck. Synthetic: the task's attempt records ([`FakeRouting::unknown`]
//! makes their read inside `work.read` an unknown outcome, as the slow
//! `execution_attempts` lookup did) and the forge. After the outage starts
//! nothing but quanta and the clock move anything.
use super::*;
use aq_delivery::retained_publication as publication;
use aq_server::playbooks::domain::delivery_runs::READ_FAILED_HOLD;
use std::sync::atomic::Ordering;

/// The `work.read` contract's deadline in the delivery source's catalog.
const READ_DEADLINE_MS: i64 = 10_000;

impl Recovery {
    /// The findings raised for the task on the internal work failure path:
    /// their cause and words.
    async fn findings(&self) -> Vec<(String, String)> {
        let sql = "SELECT request->>'input',detail FROM internal_tasks WHERE purpose='playbook_call' AND affected_kind='task' AND affected_id=$1 ORDER BY created_at_ms,id";
        let query = sqlx::query_as(sql).bind(self.task.to_string());
        query.fetch_all(&self.h.pool().await).await.unwrap()
    }
    /// The task's count of consecutive runs that ended at their read.
    async fn closed_runs(&self) -> i32 {
        let sql =
            "SELECT COALESCE((SELECT read_closed_runs FROM delivery_tasks WHERE task_id=$1),0)";
        let query = sqlx::query_scalar(sql).bind(self.task);
        query.fetch_one(&self.h.pool().await).await.unwrap()
    }
    /// What `result.publication.show` shows of the original result.
    async fn shown(&self) -> Value {
        let pool = self.h.pool().await;
        let revision: String = sqlx::query_scalar(
            "SELECT report_digest FROM profiled_result_reports WHERE report_id=$1",
        )
        .bind(self.original.result_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let mut db = pool.acquire().await.unwrap();
        let id = publication::identity(
            &mut db,
            self.original.project_id,
            self.original.result_id,
            &revision,
            Uuid::from_u128(1),
        );
        let id = id.await.unwrap();
        publication::inspect(&pool, &id, None).await.unwrap()
    }
    async fn decided_at(&self) -> i64 {
        let sql = "SELECT decided_at_ms FROM delivery_decisions WHERE result_id=$1";
        let query = sqlx::query_scalar(sql).bind(self.original.result_id);
        query.fetch_one(&self.h.pool().await).await.unwrap()
    }
}

/// A run cancelled at its read raises a finding naming the task, the run and
/// the step; when the next run, one decision repeat later, ends at its read
/// too, the result has a typed hold at once instead of no decision; once a
/// read answers, the hold ends and the playbook publishes the result.
#[tokio::test]
async fn a_result_whose_read_keeps_failing_is_held_within_one_repeat_and_delivered_once_it_reads() {
    let r = recovery().await;
    // The execution rows the held-result recheck reads, as the server keeps them.
    super::dispatch::eligible(&r.h, &r.original).await;
    let repeat = aq_role_settings::delivery::DeliveryLimits::default().decision_repeat_ms as i64;
    let announced_at = r.h.clock();
    r.h.routing.unknown.store(true, Ordering::SeqCst);

    // The first run's read answers `unknown`; at its deadline recovery closes
    // it and the engine cancels the run at its `read` step.
    for _ in 0..3 {
        r.driver.quantum().await.unwrap();
    }
    assert_eq!(r.announced().await.len(), 1);
    r.h.later(READ_DEADLINE_MS + 1);
    let runs = r
        .until("the first run is cancelled", |runs| {
            runs.len() == 1 && runs[0].status == "cancelled"
        })
        .await;
    let first = runs[0].clone();
    assert_eq!(first.step, "read", "{first:?}");
    let cancelled_at = r.h.clock();
    // Not silently: the finding names the task (its subject), the run and
    // the step. There is no decision yet: the first failure may be transient.
    let findings = r.findings().await;
    let closed: Vec<_> = (findings.iter())
        .filter(|(cause, _)| cause == "playbook_run_closed:work.read:read")
        .collect();
    assert_eq!(closed.len(), 1, "{findings:?}");
    let words = &closed[0].1;
    assert!(words.contains(&first.id), "{words}");
    assert!(words.contains("step 'read'"), "{words}");
    assert!(words.contains("outcome_unknown"), "{words}");
    assert_eq!(r.closed_runs().await, 1);
    assert!(r.shown().await["delivery_decision"].is_null());

    // At the decision repeat the result is announced again and the second
    // run's read fails the same way: it is held now, a typed decision, within
    // one repeat of the first run's end.
    r.h.later(announced_at + repeat - cancelled_at);
    let runs = r
        .until("the second run ends", |runs| {
            runs.len() == 2 && runs.iter().all(|run| run.status != "running")
        })
        .await;
    let second = runs.iter().find(|run| run.id != first.id).unwrap().clone();
    assert_eq!(r.announced().await.len(), 2);
    assert_eq!(r.closed_runs().await, 2);
    let shown = r.shown().await;
    let decision = &shown["delivery_decision"];
    assert_eq!(decision["decision"], "held", "{shown}");
    assert_eq!(decision["reason"], READ_FAILED_HOLD, "{shown}");
    let detail: String =
        sqlx::query_scalar("SELECT detail FROM delivery_decisions WHERE result_id=$1")
            .bind(r.original.result_id)
            .fetch_one(&r.h.pool().await)
            .await
            .unwrap();
    assert_eq!(
        detail,
        format!(
            "command=work.read step=read run={} class=permanent code=read_failed_attempts consecutive_runs=2",
            second.id
        )
    );
    let held_at = r.decided_at().await;
    assert!(held_at - cancelled_at <= repeat, "{held_at} {cancelled_at}");
    // One finding for the task and step, however many runs end there.
    let findings = r.findings().await;
    let closed = (findings.iter()).filter(|(cause, _)| cause.starts_with("playbook_run_closed:"));
    assert_eq!(closed.count(), 1, "{findings:?}");
    assert!(r.publications().await.is_empty());
    assert!(r.pushes().is_empty());

    // The store answers again: the held-result recheck announces the
    // result after the repeat, its read answers, the hold ends and the
    // playbook publishes the result exactly once.
    r.h.routing.unknown.store(false, Ordering::SeqCst);
    r.h.later(repeat);
    let published = r.until_published(r.original.result_id).await;
    assert_ne!(published.run, first.id);
    assert_ne!(published.run, second.id);
    assert_eq!(r.announced().await.len(), 3);
    assert_eq!(r.closed_runs().await, 0);
    assert!(
        r.shown().await["delivery_decision"].is_null(),
        "the read hold ended"
    );
    assert_eq!(r.pushes().len(), 1);
    r.driver.stop().await.unwrap();
}
