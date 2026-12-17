//! Durable identity and release evidence for one approved task retry.
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

pub const POLICY_APPROVAL_KEY: &str = "policy_retry_approval";

pub struct Anchor {
    pub project_revision: i64,
    pub predecessor: Option<Uuid>,
    pub released: bool,
    pub overridden: bool,
    pub created_at: DateTime<Utc>,
    pub checks: i32,
}

pub async fn available(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT to_regclass('owner_task_retry_intents') IS NOT NULL")
        .fetch_one(conn)
        .await
}

/// Bind retries to the last assignment in the current lineage, skipping only
/// proven never-granted closures. Generation is independent of B4's publication
/// clock. The two must agree before a release, even if clocks tie or regress.
/// An active claim always wins. Choose an offer-only budget anchor inside
/// the current lineage before falling back to ended history.
pub async fn predecessor(
    conn: &mut PgConnection,
    task: Uuid,
) -> Result<Option<Uuid>, super::Error> {
    if !available(conn).await? {
        return super::holds::latest_attempt(conn, task).await;
    }
    Ok(sqlx::query_scalar(concat!(
        "WITH history AS MATERIALIZED (
           SELECT a.attempt_id,a.holds_task,",
        crate::current_lineage_sql!(generation "a"),
        " AS generation,a.kind='profiled_v1'",
        crate::current_lineage_sql!(),
        " AS in_lineage,profiled_never_granted_valid(a.attempt_id) AS closed,
             (l.graph_task_observation#>>'{native_offer,offered,clock,server_time_ms}')::BIGINT AS offered
           FROM execution_attempts a LEFT JOIN profiled_launches l USING(attempt_id)
           WHERE a.task_id=$1
         )
         SELECT attempt_id FROM history
         ORDER BY holds_task DESC,in_lineage DESC,
           CASE WHEN in_lineage THEN closed END,
           CASE WHEN in_lineage AND NOT closed THEN generation END DESC NULLS FIRST,
           offered DESC NULLS LAST,attempt_id DESC LIMIT 1",
    ))
    .bind(task)
    .fetch_optional(conn)
    .await?)
}

pub async fn admit(
    conn: &mut PgConnection,
    operation: Uuid,
    project: Uuid,
    task: &str,
    request: Value,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    if !available(conn).await? {
        return Ok(());
    }
    let task = Uuid::parse_str(task).map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
    let predecessor = predecessor(conn, task)
        .await
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
    sqlx::query(
        "INSERT INTO owner_task_retry_intents(operation_id,project_id,project_revision,task_id,predecessor,request,next_check_at)
         SELECT $1,project_id,revision,$3,$4,$5,$6+interval '10 seconds'
         FROM project_execution_bindings WHERE project_id=$2",
    )
    .bind(operation)
    .bind(project)
    .bind(task)
    .bind(predecessor)
    .bind(request)
    .bind(now)
    .execute(conn)
    .await
    .and_then(|result| {
        if result.rows_affected() == 1 {
            Ok(())
        } else {
            Err(sqlx::Error::RowNotFound)
        }
    })
}

pub async fn anchor(pool: &PgPool, operation: Uuid) -> Result<Option<Anchor>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    if !available(&mut conn).await? {
        return Ok(None);
    }
    sqlx::query(
        "SELECT project_revision,predecessor,released_at IS NOT NULL AS released,d.created_at,i.checks,
           EXISTS(SELECT 1 FROM task_limit_overrides o WHERE o.operation_id=i.operation_id
             AND o.task_id=i.task_id AND o.attempt_id=i.predecessor) AS overridden
         FROM owner_task_retry_intents i JOIN dashboard_operations d USING(operation_id) WHERE i.operation_id=$1",
    )
    .bind(operation)
    .try_map(|row| {
        Ok(Anchor {
            project_revision: row.try_get("project_revision")?,
            predecessor: row.try_get("predecessor")?,
            released: row.try_get("released")?,
            overridden: row.try_get("overridden")?,
            created_at: row.try_get("created_at")?,
            checks: row.try_get("checks")?,
        })
    })
    .fetch_optional(&mut *conn)
    .await
}

/// An owner retry grants one start. Delivery must not turn the result of that
/// start into another approval. Never-granted offers do not consume the start;
/// a fresh start or disposition ends the earlier lineage's restriction.
pub async fn single_start_lineage(
    conn: &mut PgConnection,
    task: Uuid,
    attempt: Uuid,
) -> Result<bool, sqlx::Error> {
    if !available(conn).await? {
        return Ok(false);
    }
    let startup: bool =
        sqlx::query_scalar("SELECT to_regclass('task_startup_overrides') IS NOT NULL")
            .fetch_one(&mut *conn)
            .await?;
    let startup = if startup {
        " OR EXISTS(SELECT 1 FROM task_startup_overrides o WHERE o.operation_id=i.operation_id AND o.task_id=i.task_id)"
    } else {
        ""
    };
    let query = concat!(
        "SELECT EXISTS(SELECT 1 FROM owner_task_retry_intents i
         LEFT JOIN execution_attempts a ON a.attempt_id=i.predecessor
         JOIN execution_attempts b ON b.attempt_id=$2 AND b.task_id=i.task_id
         WHERE i.task_id=$1 AND (i.released_at IS NOT NULL
           OR EXISTS(SELECT 1 FROM task_limit_overrides o
             WHERE o.operation_id=i.operation_id AND o.task_id=i.task_id){startup}) AND COALESCE(",
        crate::current_lineage_sql!(generation "a"),
        ",0) < ",
        crate::current_lineage_sql!(generation "b"),
        " AND NOT EXISTS(SELECT 1 FROM task_fresh_starts f
           JOIN execution_attempts x ON x.attempt_id=f.attempt_id
           WHERE f.task_id=$1 AND ",
        crate::current_lineage_sql!(generation "x"),
        " > COALESCE(",
        crate::current_lineage_sql!(generation "a"),
        ",0) AND ",
        crate::current_lineage_sql!(generation "x"),
        " < ",
        crate::current_lineage_sql!(generation "b"),
        ") AND NOT EXISTS(SELECT 1 FROM profiled_stopped_dispositions d
           JOIN execution_attempts x ON x.attempt_id=d.attempt_id
           WHERE d.task_id=$1 AND ",
        crate::current_lineage_sql!(generation "x"),
        " >= COALESCE(",
        crate::current_lineage_sql!(generation "a"),
        ",0) AND ",
        crate::current_lineage_sql!(generation "x"),
        " < ",
        crate::current_lineage_sql!(generation "b"),
        "))"
    )
    .replace("{startup}", startup);
    sqlx::query_scalar(&query)
        .bind(task)
        .bind(attempt)
        .fetch_one(conn)
        .await
}

pub async fn authorized(
    conn: &mut PgConnection,
    operation: Uuid,
    task: Uuid,
    predecessor: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(
           SELECT 1 FROM project_execution_bindings b
           JOIN owner_task_retry_intents i ON i.project_id=b.project_id AND i.project_revision=b.revision
           JOIN dashboard_operations d ON d.operation_id=i.operation_id
           JOIN users u ON u.id=d.principal_id AND u.role='owner'
           WHERE i.operation_id=$1 AND i.task_id=$2 AND i.predecessor=$3
             AND d.disposition IN ('pending','unknown') FOR SHARE OF b,u,d
         )",
    )
    .bind(operation)
    .bind(task)
    .bind(predecessor)
    .fetch_one(conn)
    .await
}

/// Keep an admitted approval pending while the original attempt's proofs settle.
pub async fn wait_on(
    pool: &PgPool,
    operation: Option<Uuid>,
    code: &str,
) -> Result<bool, sqlx::Error> {
    let Some(operation) = operation.filter(|_| {
        matches!(
            code,
            "replacement_prior_execution_uncertain"
                | "replacement_effects_unreconciled"
                | "replacement_source_retention_unknown"
                | "replacement_lineage_history_unknown"
        ) || super::failed_checkpoint::Gap::from_code(code).is_some()
    }) else {
        return Ok(false);
    };
    let waiting = sqlx::query_scalar(
        "WITH marked AS (
           UPDATE owner_task_retry_intents i SET wait_reason=$2
           FROM dashboard_operations d WHERE i.operation_id=$1 AND d.operation_id=i.operation_id
           AND i.predecessor IS NOT NULL AND i.released_at IS NULL
           AND d.disposition IN ('pending','unknown') RETURNING 1
         )
         SELECT EXISTS(SELECT 1 FROM marked) OR EXISTS(
           SELECT 1 FROM owner_task_retry_intents WHERE operation_id=$1 AND released_at IS NOT NULL)",
    )
    .bind(operation)
    .bind(code)
    .fetch_one(pool)
    .await?;
    Ok(waiting)
}

/// Returns whether this transaction first recorded the operation's release evidence.
pub async fn released(
    conn: &mut PgConnection,
    operation: Uuid,
    task: Uuid,
    predecessor: Uuid,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    if !authorized(conn, operation, task, predecessor).await? {
        return Err(sqlx::Error::RowNotFound);
    }
    let result = sqlx::query(
        "UPDATE owner_task_retry_intents SET released_at=$4
         WHERE operation_id=$1 AND task_id=$2 AND predecessor=$3 AND released_at IS NULL",
    )
    .bind(operation)
    .bind(task)
    .bind(predecessor)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(result.rows_affected() == 1)
}

impl Anchor {
    /// Evidence may never arrive (for example an unretained source). Stop waiting
    /// after ten minutes or seven scheduled checks, including interrupted checks.
    /// A committed release/override must be replayed before consulting this bound.
    pub fn expired(&self, now: DateTime<Utc>) -> bool {
        self.checks >= 7 || now.signed_duration_since(self.created_at).num_seconds() >= 600
    }

    pub async fn matches(
        &self,
        pool: &PgPool,
        task: Uuid,
        revision: u64,
    ) -> Result<bool, super::Error> {
        Ok(self.project_revision as u64 == revision
            && self.predecessor == predecessor(&mut *pool.acquire().await?, task).await?)
    }
}

pub struct Due<Request, Receipt> {
    pub principal_id: Uuid,
    pub request: Request,
    pub response: Receipt,
}

pub async fn claim_due<Request: DeserializeOwned, Receipt: DeserializeOwned>(
    pool: &PgPool,
    now: DateTime<Utc>,
) -> Result<Option<Due<Request, Receipt>>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    if !available(&mut conn).await? {
        return Ok(None);
    }
    let row = sqlx::query(
        "WITH due AS (
           SELECT i.operation_id FROM owner_task_retry_intents i JOIN dashboard_operations d USING(operation_id)
           WHERE i.next_check_at <= $1 AND d.disposition IN ('pending','unknown')
           ORDER BY i.next_check_at,i.operation_id LIMIT 1 FOR UPDATE OF i SKIP LOCKED
         ), claimed AS (
           UPDATE owner_task_retry_intents i
           SET checks=LEAST(checks+1,7),next_check_at=$1+make_interval(secs=>LEAST(300,10 << checks))
           FROM due WHERE i.operation_id=due.operation_id RETURNING i.operation_id,i.request
         )
         SELECT d.principal_id,c.request-$2::text AS request,d.response
         FROM claimed c JOIN dashboard_operations d USING(operation_id)",
    )
    .bind(now)
    .bind(POLICY_APPROVAL_KEY)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|row| {
        Ok(Due {
            principal_id: row.try_get("principal_id")?,
            request: row.try_get::<sqlx::types::Json<_>, _>("request")?.0,
            response: row.try_get::<sqlx::types::Json<_>, _>("response")?.0,
        })
    })
    .transpose()
}

pub async fn due_terminations(
    pool: &PgPool,
    after: Option<Uuid>,
) -> Result<Vec<(Uuid, Uuid, Uuid, Uuid, Uuid)>, sqlx::Error> {
    sqlx::query_as(
            "SELECT DISTINCT ON(a.attempt_id) a.attempt_id,a.task_id,d.operation_id,d.principal_id,i.workspace_id \
             FROM execution_attempts a JOIN dashboard_operations d ON d.response->'subject_refs'->0->>'id'=a.task_id::text \
             JOIN dashboard_graph_intents i USING(operation_id) \
             WHERE a.kind='profiled_v1' AND a.holds_task AND d.kind IN ('task.cancel','task.delete') \
             AND d.disposition IN ('pending','unknown','confirmed') \
             AND ($1::uuid IS NULL OR a.attempt_id>$1) ORDER BY a.attempt_id,d.created_at DESC LIMIT 8",
    )
    .bind(after)
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evidence_wait_is_bounded_by_age_and_interrupted_checks() {
        let created_at = DateTime::from_timestamp(1_000, 0).unwrap();
        let mut anchor = Anchor {
            project_revision: 1,
            predecessor: Some(Uuid::new_v4()),
            released: false,
            overridden: false,
            created_at,
            checks: 0,
        };
        assert!(!anchor.expired(created_at + chrono::Duration::seconds(599)));
        assert!(anchor.expired(created_at + chrono::Duration::seconds(600)));
        anchor.checks = 6;
        assert!(!anchor.expired(created_at));
        anchor.checks = 7;
        assert!(anchor.expired(created_at));
    }
}
