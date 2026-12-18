//! Finish a batch: observe its tasks in Graph, accept each score task's score
//! from its own output file, and close the batch when every task is terminal
//! or at its deadline, whichever is first.
//!
//! The server gives the result no meaning: a finished batch is counted and
//! ranked ([`summarize`]) and, for a scored batch, folded into the loop's facts
//! ([`advance`]). What the policy does next is the policy's.
use crate::{
    output::{OutputError, parse_score},
    plan::{BatchSpec, TaskKind},
    start::Timestamp,
    summary::{Direction, LoopFacts, Summary, TaskRow, TaskState, advance, summarize},
};
use anyhow::{Context, Result};
use aq_delivery::commands::TASK_BRANCH_PREFIX;
use serde::Serialize;
use serde_json::Value;
use sqlx::{PgPool, Row, types::Json};
use uuid::Uuid;

/// The most scored runs a finished batch reports.
pub const TOP: usize = 10;

/// A batch that became finished in one [`sweep`]; reported exactly once.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Finished {
    pub batch_id: Uuid,
    pub loop_id: Uuid,
    pub project_id: Uuid,
    pub stage: String,
    pub summary: Summary,
    /// The loop's facts after this batch.
    pub facts: LoopFacts,
    /// The deadline closed the batch before every task was terminal.
    pub timed_out: bool,
}

/// The server's I/O for finishing batches.
#[async_trait::async_trait]
pub trait Port: Send + Sync {
    /// The task's Graph node; `None` when Graph has no such node.
    async fn node(&self, workspace: Uuid, task: Uuid) -> Result<Option<Value>>;
    /// Cancel the task through the owner's cancel path, at its observed version.
    async fn cancel(&self, project: Uuid, task: Uuid, version: u64) -> Result<()>;
    /// The task's output file in its pushed commit.
    async fn output(&self, task: Uuid) -> Result<Vec<u8>, OutputError>;
}

/// What Graph says about a batch task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observed {
    Open { version: u64 },
    Terminal(TaskState),
}

/// A task is terminal when its Graph node is completed (finished), canceled
/// or deleted (cancelled), or retired (failed). A node Graph no longer has
/// counts as deleted.
pub fn observe(node: Option<&Value>) -> Observed {
    let Some(node) = node else {
        return Observed::Terminal(TaskState::Cancelled);
    };
    if node["deleted"] == true {
        return Observed::Terminal(TaskState::Cancelled);
    }
    if node["retired"] == true {
        return Observed::Terminal(TaskState::Failed);
    }
    match node["task_state"].as_str() {
        Some("completed") => Observed::Terminal(TaskState::Finished),
        Some("canceled") => Observed::Terminal(TaskState::Cancelled),
        _ => Observed::Open {
            version: node["version"].as_u64().unwrap_or(0),
        },
    }
}

/// One pass over open batches. Returns batches that became finished in this
/// pass; a batch whose pass fails is left for the next one.
pub async fn sweep(pool: &PgPool, port: &impl Port, now: Timestamp) -> Vec<Finished> {
    let open: Vec<(Uuid,)> = match sqlx::query_as(
        "SELECT id FROM research_batches WHERE state<>'finished' ORDER BY deadline_at,id",
    )
    .fetch_all(pool)
    .await
    {
        Ok(open) => open,
        Err(error) => {
            tracing::warn!(%error, "research batches could not be listed");
            return Vec::new();
        }
    };
    let mut finished = Vec::new();
    for (batch,) in open {
        match finish(pool, port, batch, now).await {
            Ok(Some(batch)) => finished.push(batch),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(batch_id = %batch, error = %format!("{error:#}"), "research batch finish will retry");
            }
        }
    }
    finished
}

async fn finish(
    pool: &PgPool,
    port: &impl Port,
    batch: Uuid,
    now: Timestamp,
) -> Result<Option<Finished>> {
    let Some(row) = sqlx::query(
        "SELECT b.state, b.deadline_at, l.project_id,
                COALESCE((b.graph_plan->>'workspace')::uuid,
                         (SELECT (p.binding->>'graph_workspace_id')::uuid
                          FROM project_execution_bindings p WHERE p.project_id=l.project_id))
                  AS workspace
         FROM research_batches b JOIN research_loops l ON l.id=b.loop_id
         WHERE b.id=$1 AND b.state<>'finished'",
    )
    .bind(batch)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    let state: String = row.try_get("state")?;
    let deadline: Timestamp = row.try_get("deadline_at")?;
    let project: Uuid = row.try_get("project_id")?;
    let workspace: Option<Uuid> = row.try_get("workspace")?;
    let timed_out = now >= deadline;
    // Until every chunk is posted the batch can close only at its deadline.
    if state == "creating" && !timed_out {
        return Ok(None);
    }
    let workspace = workspace.context("the loop's project has no Graph workspace")?;

    let pending: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT task_id,kind FROM research_tasks
         WHERE batch_id=$1 AND state='pending' ORDER BY item_index,kind",
    )
    .bind(batch)
    .fetch_all(pool)
    .await?;
    let mut open = Vec::new();
    for (task, kind) in pending {
        let node = match port.node(workspace, task).await {
            Ok(node) => node,
            // At the deadline an unreadable task is closed with the rest.
            Err(error) if timed_out => {
                tracing::warn!(%task, %error, "research task unreadable at its batch deadline");
                open.push((task, None));
                continue;
            }
            Err(error) => return Err(error),
        };
        match observe(node.as_ref()) {
            Observed::Open { version } => open.push((task, Some(version))),
            Observed::Terminal(state) => record(pool, port, task, &kind, state).await?,
        }
    }
    if !open.is_empty() && !timed_out {
        return Ok(None);
    }
    // A stuck task must not stall the loop: a failed cancel is logged and
    // the task is still counted cancelled.
    for (task, version) in &open {
        if let Some(version) = version
            && let Err(error) = port.cancel(project, *task, *version).await
        {
            tracing::warn!(%task, error = %format!("{error:#}"), "research task cancel at deadline failed");
        }
    }
    close(pool, batch, now, !open.is_empty()).await
}

/// Record one task's terminal state; a completed score task's score is read
/// from its own output file. Any read or parse failure leaves it unscored.
async fn record(
    pool: &PgPool,
    port: &impl Port,
    task: Uuid,
    kind: &str,
    state: TaskState,
) -> Result<()> {
    let score = if kind == TaskKind::Score.as_str() && state == TaskState::Finished {
        match port
            .output(task)
            .await
            .and_then(|bytes| parse_score(&bytes))
        {
            Ok(score) => Some(score),
            Err(error) => {
                tracing::info!(%task, %error, "research score task left its run unscored");
                None
            }
        }
    } else {
        None
    };
    sqlx::query("UPDATE research_tasks SET state=$2,score=$3 WHERE task_id=$1 AND state='pending'")
        .bind(task)
        .bind(state.as_str())
        .bind(score)
        .execute(pool)
        .await?;
    Ok(())
}

/// Mark the batch finished, with `finished_event_at`, in one transaction, so
/// only one pass reports it.
async fn close(
    pool: &PgPool,
    batch: Uuid,
    now: Timestamp,
    timed_out: bool,
) -> Result<Option<Finished>> {
    let mut tx = pool.begin().await?;
    let Some(row) = sqlx::query(
        "SELECT loop_id,stage,spec FROM research_batches
         WHERE id=$1 AND state<>'finished' FOR UPDATE",
    )
    .bind(batch)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    let loop_id: Uuid = row.try_get("loop_id")?;
    let stage: String = row.try_get("stage")?;
    let Json(spec): Json<BatchSpec> = row.try_get("spec")?;
    sqlx::query(
        "UPDATE research_tasks SET state='cancelled' WHERE batch_id=$1 AND state='pending'",
    )
    .bind(batch)
    .execute(&mut *tx)
    .await?;
    let rows = task_rows(&mut *tx, batch).await?;
    let lp = sqlx::query(
        "SELECT project_id,direction,round,best_score,best_task,rounds_since_improvement
         FROM research_loops WHERE id=$1 FOR UPDATE",
    )
    .bind(loop_id)
    .fetch_one(&mut *tx)
    .await?;
    let project_id: Uuid = lp.try_get("project_id")?;
    let direction =
        Direction::parse(lp.try_get("direction")?).context("research loop direction")?;
    let facts = LoopFacts {
        round: u32::try_from(lp.try_get::<i64, _>("round")?)?,
        best_score: lp.try_get("best_score")?,
        best_task: lp.try_get("best_task")?,
        rounds_since_improvement: u32::try_from(lp.try_get::<i64, _>("rounds_since_improvement")?)?,
    };
    let summary = summarize(&rows, direction, TOP);
    let facts = if spec.score.is_some() {
        let mut next = advance(&facts, &summary, direction);
        next.round = next.round.saturating_add(1);
        sqlx::query(
            "UPDATE research_loops
             SET round=$2,best_score=$3,best_task=$4,rounds_since_improvement=$5 WHERE id=$1",
        )
        .bind(loop_id)
        .bind(i64::from(next.round))
        .bind(next.best_score)
        .bind(next.best_task)
        .bind(i64::from(next.rounds_since_improvement))
        .execute(&mut *tx)
        .await?;
        next
    } else {
        facts
    };
    sqlx::query(
        "UPDATE research_batches SET state='finished',finished_at=$2,finished_event_at=$2
         WHERE id=$1",
    )
    .bind(batch)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(Finished {
        batch_id: batch,
        loop_id,
        project_id,
        stage,
        summary,
        facts,
        timed_out,
    }))
}

/// The batch's task rows, in item order.
async fn task_rows<'e>(db: impl sqlx::PgExecutor<'e>, batch: Uuid) -> Result<Vec<TaskRow>> {
    sqlx::query(
        "SELECT task_id,item_index,kind,pair_run,state,score FROM research_tasks
         WHERE batch_id=$1 ORDER BY item_index,kind",
    )
    .bind(batch)
    .fetch_all(db)
    .await?
    .into_iter()
    .map(|row| {
        Ok(TaskRow {
            task: row.try_get("task_id")?,
            item_index: u32::try_from(row.try_get::<i64, _>("item_index")?)?,
            kind: TaskKind::parse(row.try_get("kind")?).context("research task kind")?,
            pair_run: row.try_get("pair_run")?,
            state: TaskState::parse(row.try_get("state")?).context("research task state")?,
            score: row.try_get("score")?,
        })
    })
    .collect()
}

/// How many tasks the batch created.
pub async fn task_count(pool: &PgPool, batch: Uuid) -> Result<u32> {
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM research_tasks WHERE batch_id=$1")
        .bind(batch)
        .fetch_one(pool)
        .await?;
    Ok(u32::try_from(count)?)
}

/// A batch that [`sweep`] already finished, reported again from what is
/// stored: its summary, and the loop's facts as they are now. For a report
/// whose first delivery was lost, or a second start of the same batch.
/// `None` while the batch is not finished.
pub async fn reported(pool: &PgPool, batch: Uuid) -> Result<Option<Finished>> {
    let Some(row) = sqlx::query(
        "SELECT b.loop_id,b.stage,b.finished_at>=b.deadline_at AS timed_out,
                l.project_id,l.direction,l.round,l.best_score,l.best_task,l.rounds_since_improvement
         FROM research_batches b JOIN research_loops l ON l.id=b.loop_id
         WHERE b.id=$1 AND b.state='finished'",
    )
    .bind(batch)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    let direction =
        Direction::parse(row.try_get("direction")?).context("research loop direction")?;
    let rows = task_rows(pool, batch).await?;
    Ok(Some(Finished {
        batch_id: batch,
        loop_id: row.try_get("loop_id")?,
        project_id: row.try_get("project_id")?,
        stage: row.try_get("stage")?,
        summary: summarize(&rows, direction, TOP),
        facts: LoopFacts {
            round: u32::try_from(row.try_get::<i64, _>("round")?)?,
            best_score: row.try_get("best_score")?,
            best_task: row.try_get("best_task")?,
            rounds_since_improvement: u32::try_from(
                row.try_get::<i64, _>("rounds_since_improvement")?,
            )?,
        },
        timed_out: row.try_get("timed_out")?,
    }))
}

/// Where a research task's output file is: its project's repository and the
/// head the task last pushed to its task branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputSource {
    pub repository_id: Uuid,
    pub binding_generation: u64,
    pub head: Option<String>,
}

/// `None` when the task is not a research task or its project has no
/// repository binding.
pub async fn output_source(pool: &PgPool, task: Uuid) -> sqlx::Result<Option<OutputSource>> {
    let row: Option<(Option<Uuid>, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT (pb.binding->>'repository_id')::uuid,
                (pb.binding->>'repository_binding_generation')::bigint,
                (SELECT p.head
                 FROM execution_attempts a
                 JOIN delivery_git_grants g USING (attempt_id)
                 JOIN delivery_pushed_results p USING (attempt_id)
                 WHERE a.task_id = t.task_id
                   AND g.repository_id = (pb.binding->>'repository_id')::uuid
                   AND g.task_ref = $2 || t.task_id::text AND p.task_ref = g.task_ref
                   AND p.head IS NOT NULL
                 ORDER BY p.created_at DESC, p.report_id DESC LIMIT 1)
         FROM research_tasks t
         JOIN research_batches b ON b.id = t.batch_id
         JOIN research_loops l ON l.id = b.loop_id
         JOIN project_execution_bindings pb ON pb.project_id = l.project_id
         WHERE t.task_id = $1",
    )
    .bind(task)
    .bind(TASK_BRANCH_PREFIX)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|(repository, generation, head)| {
        Some(OutputSource {
            repository_id: repository?,
            binding_generation: u64::try_from(generation?).ok()?,
            head,
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn graph_terminal_states_map_to_task_states() {
        let node = |state: &str| json!({"task_state": state, "version": 4, "deleted": false, "retired": false});
        assert_eq!(
            observe(Some(&node("active"))),
            Observed::Open { version: 4 }
        );
        assert_eq!(observe(Some(&node("draft"))), Observed::Open { version: 4 });
        assert_eq!(
            observe(Some(&node("completed"))),
            Observed::Terminal(TaskState::Finished)
        );
        assert_eq!(
            observe(Some(&node("canceled"))),
            Observed::Terminal(TaskState::Cancelled)
        );
        let mut retired = node("active");
        retired["retired"] = json!(true);
        assert_eq!(
            observe(Some(&retired)),
            Observed::Terminal(TaskState::Failed)
        );
        let mut deleted = node("active");
        deleted["deleted"] = json!(true);
        assert_eq!(
            observe(Some(&deleted)),
            Observed::Terminal(TaskState::Cancelled)
        );
        assert_eq!(observe(None), Observed::Terminal(TaskState::Cancelled));
    }
}
