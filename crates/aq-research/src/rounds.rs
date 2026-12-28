//! A loop's rounds: one run of the policy is one round, started by one
//! `aq.research.round_started`. Starting a round queues its event; the driver
//! sends each queued event once ([`due`], [`announced`]).
use crate::{
    report,
    start::{StartRefusal, Timestamp},
    summary::LoopFacts,
};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

/// A research loop as the commands that name it see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loop {
    pub id: Uuid,
    pub project_id: Uuid,
    pub source_id: String,
    pub running: bool,
}

pub async fn find(pool: &PgPool, id: Uuid) -> sqlx::Result<Option<Loop>> {
    let row: Option<(Uuid, String, String)> =
        sqlx::query_as("SELECT project_id,source_id,state FROM research_loops WHERE id=$1")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(project_id, source_id, state)| Loop {
        id,
        project_id,
        source_id,
        running: state == "running",
    }))
}

/// The tasks a research command's task input names, in item order: the
/// task itself when it is a task of one of the loop's batches, or, when it
/// names one of the loop's batches (the `batch` its join returned), that
/// batch's run tasks that finished. A finished unscored stage reports no
/// task id, so this is how a policy names the output of its plan or review
/// stage. `None` when it names neither.
pub async fn named_tasks(
    pool: &PgPool,
    loop_id: Uuid,
    id: Uuid,
) -> sqlx::Result<Option<Vec<Uuid>>> {
    let own: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM research_tasks t JOIN research_batches b ON b.id=t.batch_id
                       WHERE t.task_id=$1 AND b.loop_id=$2)",
    )
    .bind(id)
    .bind(loop_id)
    .fetch_one(pool)
    .await?;
    if own {
        return Ok(Some(vec![id]));
    }
    let batch: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM research_batches WHERE id=$1 AND loop_id=$2)",
    )
    .bind(id)
    .bind(loop_id)
    .fetch_one(pool)
    .await?;
    if !batch {
        return Ok(None);
    }
    let tasks = sqlx::query_scalar(
        "SELECT task_id FROM research_tasks
         WHERE batch_id=$1 AND kind='run' AND state='finished' ORDER BY item_index",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    Ok(Some(tasks))
}

/// Starts the loop's next round and queues its `aq.research.round_started`,
/// with the loop's facts as they are now. The round is one more than both
/// the loop's scored rounds and the last round started, so a round with no
/// scored batch still starts a new one. The same `operation` answers the
/// round it started. A stopped loop starts none: [`StartRefusal::LoopStopped`].
pub async fn start(
    pool: &PgPool,
    loop_id: Uuid,
    operation: Uuid,
    now: Timestamp,
) -> Result<u32, StartRefusal> {
    let unavailable = |error: sqlx::Error| {
        tracing::warn!(%error, "research round store unavailable");
        StartRefusal::InvalidSpec(crate::plan::PlanError::Unavailable)
    };
    let mut tx = pool.begin().await.map_err(unavailable)?;
    // Serializes with stop_loop, batch admission and other round starts.
    let row = sqlx::query(
        "SELECT state,round,best_score,best_task,rounds_since_improvement
         FROM research_loops WHERE id=$1 FOR UPDATE",
    )
    .bind(loop_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(unavailable)?;
    let started: Option<i64> =
        sqlx::query_scalar("SELECT round FROM research_rounds WHERE operation_id=$1")
            .bind(operation)
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?;
    if let Some(round) = started {
        return u32::try_from(round).map_err(|_| StartRefusal::LoopStopped);
    }
    let Some(row) = row.filter(|row| row.get::<String, _>("state") == "running") else {
        return Err(StartRefusal::LoopStopped);
    };
    let last: i64 =
        sqlx::query_scalar("SELECT COALESCE(max(round),0) FROM research_rounds WHERE loop_id=$1")
            .bind(loop_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(unavailable)?;
    let round = row.get::<i64, _>("round").max(last) + 1;
    sqlx::query(
        "INSERT INTO research_rounds(loop_id,round,operation_id,best_score,best_task,
            rounds_since_improvement,requested_at)
         VALUES($1,$2,$3,$4,$5,$6,$7)",
    )
    .bind(loop_id)
    .bind(round)
    .bind(operation)
    .bind(row.get::<Option<f64>, _>("best_score"))
    .bind(row.get::<Option<Uuid>, _>("best_task"))
    .bind(row.get::<i64, _>("rounds_since_improvement"))
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(unavailable)?;
    tx.commit().await.map_err(unavailable)?;
    u32::try_from(round).map_err(|_| StartRefusal::LoopStopped)
}

/// A started round whose event has not been sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Due {
    pub loop_id: Uuid,
    pub project_id: Uuid,
    pub round: u32,
    pub facts: LoopFacts,
}

impl Due {
    /// The payload of its `aq.research.round_started`.
    pub fn payload(&self) -> Value {
        report::round_started(self.project_id, self.loop_id, self.round, &self.facts)
    }
}

/// At most `limit` rounds of running loops whose event has not been sent,
/// the oldest first; with `project`, only that project's.
pub async fn due(
    conn: &mut PgConnection,
    project: Option<Uuid>,
    limit: u32,
) -> sqlx::Result<Vec<Due>> {
    let rows = sqlx::query(
        "SELECT r.loop_id,l.project_id,r.round,r.best_score,r.best_task,r.rounds_since_improvement
         FROM research_rounds r JOIN research_loops l ON l.id=r.loop_id
         WHERE r.announced_at IS NULL AND l.state='running'
           AND ($1::uuid IS NULL OR l.project_id=$1)
         ORDER BY r.requested_at,r.loop_id,r.round LIMIT $2
         FOR UPDATE OF r SKIP LOCKED",
    )
    .bind(project)
    .bind(i64::from(limit))
    .fetch_all(conn)
    .await?;
    rows.into_iter()
        .map(|row| {
            let round = u32::try_from(row.try_get::<i64, _>("round")?)
                .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
            let since = u32::try_from(row.try_get::<i64, _>("rounds_since_improvement")?)
                .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
            Ok(Due {
                loop_id: row.try_get("loop_id")?,
                project_id: row.try_get("project_id")?,
                round,
                facts: LoopFacts {
                    round,
                    best_score: row.try_get("best_score")?,
                    best_task: row.try_get("best_task")?,
                    rounds_since_improvement: since,
                },
            })
        })
        .collect()
}

/// Records that the round's event was queued, in the caller's transaction.
pub async fn announced(
    conn: &mut PgConnection,
    loop_id: Uuid,
    round: u32,
    now: Timestamp,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE research_rounds SET announced_at=$3 WHERE loop_id=$1 AND round=$2")
        .bind(loop_id)
        .bind(i64::from(round))
        .bind(now)
        .execute(conn)
        .await?;
    Ok(())
}
