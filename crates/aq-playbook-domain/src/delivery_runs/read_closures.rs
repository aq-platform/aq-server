//! Task 171e1ace: a delivery event run whose `work.read` ended without an
//! answer (the host refused it, or recovery closed it after it answered
//! `unknown`, and the engine cancelled the run at that step). Before this, such
//! a run ended silently: the result was announced again after the decision
//! repeat, and when every read failed the same way no decision was ever
//! recorded (`result.publication.show` kept `delivery_decision: null`).
//!
//! Now each such run is counted for the result it was started for and raises
//! one supervisor finding per task and step that names the task, the run and
//! the step. The second consecutive run of the same result that ends at its
//! read holds the result as [`READ_FAILED_HOLD`], a typed decision whose
//! detail names the latest run, the step and the cause. That hold carries no
//! facts digest, so the held-result recheck announces it again once per
//! decision repeat; the first read that answers ends the hold and the count
//! ([`read_answered`]), and the playbook decides from there.
use super::*;
use crate::host_rejection::Rejection;

/// The hold of a result whose delivery runs keep ending at their `work.read`.
pub const READ_FAILED_HOLD: &str = "delivery_read_failed";

/// The consecutive run of one result whose read ended without an answer at
/// which the result is held: the first may be transient, the second is not.
pub const HOLD_AFTER_RUNS: i32 = 2;

/// What [`DeliveryRuns::read_closed`] recorded for one run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadClosure {
    pub task: Uuid,
    pub result: Uuid,
    /// The playbook step the run ended at, as the finding and the hold name it.
    pub step: String,
    /// Consecutive runs of this result whose read ended without an answer.
    pub runs: i32,
    /// The result is held as [`READ_FAILED_HOLD`] now.
    pub held: bool,
    /// This run raised the supervisor finding (once per task and step).
    pub finding: Option<Uuid>,
}

/// A playbook step name as a finding, a hold detail or a log line shows it:
/// the authored identifier's safe characters, bounded.
pub fn step_name(step: &str) -> String {
    let name: String = step
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(64)
        .collect();
    if name.is_empty() {
        "unknown".into()
    } else {
        name
    }
}

/// The hold's detail: the command, the step, the latest run and its cause.
pub fn hold_detail(step: &str, run: &str, cause: &Rejection, runs: i32) -> String {
    let run: String = run.chars().filter(|c| !c.is_control()).take(128).collect();
    format!(
        "command=work.read step={step} run={run} class={} code={} consecutive_runs={runs}",
        cause.class.as_str(),
        cause.code
    )
}

/// The supervisor's finding: what failed, where, and what happens next.
fn finding_words(step: &str, run: &str, cause: &Rejection) -> String {
    let run: String = run.chars().filter(|c| !c.is_control()).take(128).collect();
    format!(
        "Delivery run {run} of this task ended at its step '{step}': the server could not \
         answer its work.read ({}, {}), so the run was cancelled without a delivery decision. \
         Delivery announces the result again after the decision repeat interval; if the next \
         run ends the same way, the result is held as {READ_FAILED_HOLD} and rechecked on \
         that interval until a read answers. Required action: {}.",
        cause.class.as_str(),
        cause.code,
        cause.required_action
    )
}

impl DeliveryRuns<'_> {
    /// Records that `intent`, the `work.read` of event run `root`, ended
    /// without an answer for `cause` (the run ends at that step). Nothing is
    /// recorded for a manual run, a run of another task or project, or a
    /// result that is no longer the task's latest. Replays of the same run
    /// count once and raise nothing new.
    pub async fn read_closed(
        &self,
        db: &mut Transaction<'_, Postgres>,
        intent: &Intent,
        root: &str,
        cause: &Rejection,
        now: i64,
    ) -> Result<Option<ReadClosure>> {
        let event = match origin(db, self.namespace, root).await {
            Ok(Some(event)) => event,
            // A manual run, or an event run without a trusted delivery origin.
            Ok(None) | Err(Error::Forbidden) => return Ok(None),
            Err(error) => return Err(error),
        };
        if intent.command.name != "work.read"
            || intent.input["subject"]["id"] != event.task_id.to_string()
            || (event.project_id != self.namespace.project_id
                && !(self.installation_routing || cfg!(feature = "scoped_playbooks")))
        {
            return Ok(None);
        }
        // Not the locking check (`lock_current`): this runs in the host's
        // recovery and refusal path and must not wait on the attempt row.
        let current = self.results.latest_in(db, event.task_id).await?;
        if !current.is_some_and(|latest| latest.matches_event(&event)) {
            return Ok(None);
        }
        let runs: i32 = sqlx::query_scalar(
            "INSERT INTO delivery_tasks(task_id,read_closed_result_id,read_closed_run,read_closed_runs)
             VALUES($1,$2,$3,1)
             ON CONFLICT(task_id) DO UPDATE SET
               read_closed_runs=CASE
                 WHEN delivery_tasks.read_closed_result_id IS DISTINCT FROM EXCLUDED.read_closed_result_id THEN 1
                 WHEN delivery_tasks.read_closed_run=EXCLUDED.read_closed_run THEN delivery_tasks.read_closed_runs
                 ELSE LEAST(delivery_tasks.read_closed_runs+1,1000000) END,
               read_closed_result_id=EXCLUDED.read_closed_result_id,
               read_closed_run=EXCLUDED.read_closed_run
             RETURNING read_closed_runs",
        )
        .bind(event.task_id)
        .bind(event.result_id)
        .bind(root)
        .fetch_one(&mut **db)
        .await?;
        let step = step_name(&intent.step);
        let held = runs >= HOLD_AFTER_RUNS
            && self
                .hold_read_failed(db, &event, &hold_detail(&step, root, cause, runs), now)
                .await?;
        let finding = crate::host_rejection::notify_run_closed(
            db,
            now,
            (event.task_id, event.project_id),
            &intent.command.name,
            &step,
            &finding_words(&step, root, cause),
        )
        .await?;
        Ok(Some(ReadClosure {
            task: event.task_id,
            result: event.result_id,
            step,
            runs,
            held,
            finding,
        }))
    }

    /// Holds `event`'s result as [`READ_FAILED_HOLD`] unless a decision or
    /// another hold is recorded for it; a hold of its own is renewed. Its
    /// facts digest is `''`, which no held-result digest equals, so the
    /// recheck announces it again once per decision repeat
    /// (`delivery_store::moved_holds`). Whether the result is held so now.
    async fn hold_read_failed(
        &self,
        db: &mut Transaction<'_, Postgres>,
        event: &ResultReady,
        detail: &str,
        now: i64,
    ) -> Result<bool> {
        let held = sqlx::query(
            "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,detail,decided_at_ms,facts_digest)
             VALUES($1,$2,'held',$3,$4,$5,'')
             ON CONFLICT(result_id) DO UPDATE SET detail=EXCLUDED.detail,
               decided_at_ms=EXCLUDED.decided_at_ms,facts_digest=''
             WHERE delivery_decisions.task_id=EXCLUDED.task_id
               AND delivery_decisions.decision='held' AND delivery_decisions.reason=EXCLUDED.reason",
        )
        .bind(event.result_id)
        .bind(event.task_id)
        .bind(READ_FAILED_HOLD)
        .bind(detail)
        .bind(now.max(1))
        .execute(&mut **db)
        .await?;
        Ok(held.rows_affected() == 1)
    }
}

/// A delivery `work.read` of `task` answered: the run of reads that ended
/// without an answer is over, and a [`READ_FAILED_HOLD`] of the task's
/// results ends with it, so the run that read decides. Whether a hold ended.
pub async fn read_answered(db: &mut PgConnection, task: Uuid) -> Result<bool> {
    sqlx::query(
        "UPDATE delivery_tasks SET read_closed_result_id=NULL,read_closed_run=NULL,read_closed_runs=0
         WHERE task_id=$1 AND read_closed_run IS NOT NULL",
    )
    .bind(task)
    .execute(&mut *db)
    .await?;
    let ended = sqlx::query(
        "DELETE FROM delivery_decisions WHERE task_id=$1 AND decision='held' AND reason=$2",
    )
    .bind(task)
    .bind(READ_FAILED_HOLD)
    .execute(&mut *db)
    .await?;
    Ok(ended.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_rejection::{ReadStep, classify};

    #[test]
    fn a_step_name_keeps_only_identifier_characters() {
        assert_eq!(step_name("read"), "read");
        assert_eq!(step_name("read\n<x>"), "readx");
        assert_eq!(step_name(""), "unknown");
        assert_eq!(step_name(&"s".repeat(200)).len(), 64);
    }

    #[test]
    fn the_hold_detail_names_the_step_the_run_and_the_cause_within_its_bound() {
        let cause = ReadStep::GraphNode.rejection();
        let run = format!("event-sha256:{}", "a".repeat(64));
        let detail = hold_detail("read", &run, &cause, 2);
        assert_eq!(
            detail,
            format!(
                "command=work.read step=read run={run} class=permanent \
                 code=read_failed_graph_node consecutive_runs=2"
            )
        );
        let longest = hold_detail(&"s".repeat(64), &"r".repeat(512), &cause, 1_000_000);
        assert!(longest.len() <= 1024, "{}", longest.len());
        let words = finding_words("read", &run, &classify(None));
        assert!(words.contains(&run) && words.contains("'read'"), "{words}");
        assert!(words.contains("no_host_answer") && words.contains(READ_FAILED_HOLD));
    }
}
