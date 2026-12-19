//! All checks on default-branch heads, independent of merge policy.
use crate::{
    ChecksState, DeliveryError,
    commands::{Delivery, DeliveryTarget},
    github::GitHubApiError,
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

/// Why one default-branch observation was not recorded.
#[derive(Debug, thiserror::Error)]
pub enum ObserveError {
    /// The GitHub read failed, with GitHub's own reason. The read never uses
    /// aq-git, so it must not be reported as an aq-git transport failure.
    #[error("default branch read through the GitHub App failed: {0}")]
    Forge(#[source] GitHubApiError),
    #[error(transparent)]
    Record(#[from] DeliveryError),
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
    ) -> Result<(), ObserveError> {
        let read = self
            .github
            .default_branch_checks(&target.github, &target.default_branch)
            .await
<<<<<<< HEAD
            .map_err(ObserveError::Forge)?;
        Ok(record(pool, project, &read, now).await?)
=======
            .map_err(|error| DeliveryError::forge(&error))?;
        record(pool, project, &read, now).await
>>>>>>> refs/remotes/central/main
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
<<<<<<< HEAD
mod tests {
    use super::*;
    use crate::commands::GitTarget;
    use crate::policy::GitHubRepository;

    /// A forge failure is reported with the forge's reason, never as aq-git
    /// transport (deploy of 1d6dc129: every project logged "aq-git transport
    /// unavailable" although this read never reaches aq-git).
    #[tokio::test]
    async fn a_forge_failure_is_not_reported_as_aq_git_transport() {
        let dir = tempfile::tempdir().unwrap();
        // No aq-git listens here: the read must not need it.
        let delivery = Delivery::configured(&dir.path().join("absent.sock"), None);
        // Never connected: a forge failure records nothing.
        let pool = PgPool::connect_lazy("postgres://unused@127.0.0.1:1/unused").unwrap();
        let target = DeliveryTarget {
            git: GitTarget {
                repository_id: Uuid::new_v4(),
                binding_generation: 1,
            },
            github: GitHubRepository {
                owner: "acme".into(),
                name: "widgets".into(),
            },
            default_branch: "main".into(),
        };
        let error = delivery
            .observe_default_branch(&pool, Uuid::new_v4(), &target, 0)
            .await
            .unwrap_err();
        assert!(
            matches!(error, ObserveError::Forge(GitHubApiError::Unconfigured)),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("github_unconfigured"), "{message}");
        assert!(!message.contains("aq-git"), "{message}");
    }
}
=======
mod tests;
>>>>>>> refs/remotes/central/main
