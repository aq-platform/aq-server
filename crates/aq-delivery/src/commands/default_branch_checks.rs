//! All checks on default-branch heads, independent of merge policy.
use crate::{
    ChecksState, DeliveryError,
    commands::{Delivery, DeliveryTarget},
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

/// The forge's complete evaluation of one immutable head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadChecks {
    pub head: String,
    pub state: ChecksState,
    pub failing: Vec<String>,
}

/// A retained observation. `red_since_ms` survives repeated reads of a red head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub project_id: Uuid,
    pub head: String,
    pub observed_at_ms: i64,
    pub state: String,
    pub failing: sqlx::types::Json<Vec<String>>,
    pub merged_by_task: Option<Uuid>,
    pub red_since_ms: Option<i64>,
}

impl Delivery {
    /// Read through the App, record the observation, and roll per-project history.
    /// A forge failure records nothing; the next sync can try again. It is
    /// [`DeliveryError::Forge`] with GitHub's class and sanitized reason, never
    /// aq-git transport: this read makes no aq-git call.
    pub async fn observe_default_branch(
        &self,
        pool: &PgPool,
        project: Uuid,
        target: &DeliveryTarget,
        now: i64,
    ) -> Result<(), DeliveryError> {
        let read = self
            .github
            .default_branch_checks(&target.github, &target.default_branch)
            .await
            .map_err(|error| DeliveryError::forge(&error))?;
        record(pool, project, &read, now).await
    }
}

/// Persist one complete forge read and retain the configured history.
pub async fn record(
    pool: &PgPool,
    project: Uuid,
    read: &HeadChecks,
    now: i64,
) -> Result<(), DeliveryError> {
    let (limits, _) = aq_role_settings::supervisor_limits(pool)
        .await
        .map_err(|_| DeliveryError::Protocol)?;
    let state = match read.state {
        ChecksState::Passed => "green",
        ChecksState::Failed => "red",
        ChecksState::Pending => "pending",
    };
    let mut tx = pool.begin().await?;
    // Serialize history updates and retention for this project.
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('aq.default-branch-checks/'||$1::text,0))",
    )
    .bind(project)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO default_branch_checks(project_id,head,observed_at_ms,state,failing,merged_by_task,red_since_ms) \
            VALUES($1,$2,$3,$4,$5,(SELECT task_id FROM delivery_merge_evidence WHERE project_id=$1 AND merge_sha=$2 ORDER BY observed_at_ms DESC LIMIT 1),CASE WHEN $4='red' THEN $3 END) \
            ON CONFLICT(project_id,head) DO UPDATE SET observed_at_ms=EXCLUDED.observed_at_ms,state=EXCLUDED.state,failing=EXCLUDED.failing, \
            merged_by_task=COALESCE(EXCLUDED.merged_by_task,default_branch_checks.merged_by_task), \
            red_since_ms=CASE WHEN EXCLUDED.state='red' THEN COALESCE(default_branch_checks.red_since_ms,EXCLUDED.red_since_ms) END \
            WHERE default_branch_checks.observed_at_ms<=EXCLUDED.observed_at_ms")
            .bind(project).bind(&read.head).bind(now).bind(state)
            .bind(sqlx::types::Json(&read.failing)).execute(&mut *tx).await?;
    if limits.mail_retained_messages > 0 {
        sqlx::query("DELETE FROM default_branch_checks WHERE project_id=$1 AND head IN \
                (SELECT head FROM default_branch_checks WHERE project_id=$1 ORDER BY observed_at_ms DESC,head OFFSET $2)")
                .bind(project).bind(i64::try_from(limits.mail_retained_messages).unwrap_or(i64::MAX))
                .execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests;
