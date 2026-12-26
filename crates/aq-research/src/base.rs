//! Resolve a dependent task's source from its base task's recorded execution.
use aq_delivery::commands::{GitFailure, GitTarget, SocketGit, TASK_BRANCH_PREFIX};
use serde::{Deserialize, Serialize};
use sqlx::PgExecutor;
use uuid::Uuid;

/// Evidence retained with a source admission. A pushed head must still be
/// available on the base task's branch when publishing a Git grant.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub task: Uuid,
    pub pushed_from: Option<Uuid>,
}

impl Origin {
    pub fn from_observation(bytes: &[u8]) -> Option<Self> {
        #[derive(Deserialize)]
        struct Observation {
            evidence: Evidence,
        }
        #[derive(Deserialize)]
        struct Evidence {
            research_base: Option<Origin>,
        }
        serde_json::from_slice::<Observation>(bytes)
            .ok()?
            .evidence
            .research_base
    }
}

pub struct Base {
    pub origin: Origin,
    pub head: Option<String>,
}

/// Scores store their paired run as `base_task`. Other batch tasks may also
/// name an earlier task. Scope the lookup to the loop's project and the exact
/// task branch in the bound repository.
pub async fn load<'e>(
    executor: impl PgExecutor<'e>,
    project: Uuid,
    repository: &GitTarget,
    task: Uuid,
) -> sqlx::Result<Option<Base>> {
    let sql = include_str!("base.sql").replace(
        "{same_binding}",
        &aq_delivery::binding_refs::refs_only_sql(
            "$3::uuid",
            "(l.execution_spec#>>'{source,repository_binding_generation}')::bigint",
            "$5::bigint",
        ),
    );
    let row: Option<(Uuid, Option<String>, Option<String>)> = sqlx::query_as(&sql)
        .bind(task)
        .bind(project)
        .bind(repository.repository_id)
        .bind(TASK_BRANCH_PREFIX)
        .bind(i64::try_from(repository.binding_generation).unwrap_or(-1))
        .fetch_optional(executor)
        .await?;
    Ok(row.map(|(base, pushed, start)| Base {
        origin: Origin {
            task,
            pushed_from: pushed.as_ref().map(|_| base),
        },
        head: pushed.or(start),
    }))
}

fn handle(repository: &GitTarget, head: &str) -> Uuid {
    let key = format!("aq.research.base/{}/{head}", repository.binding_generation);
    Uuid::new_v5(&repository.repository_id, key.as_bytes())
}

pub async fn retain(
    git: &SocketGit,
    repository: &GitTarget,
    head: &str,
) -> Result<Uuid, GitFailure> {
    let handle = handle(repository, head);
    git.retain_commit(repository, handle, head).await?;
    Ok(handle)
}

pub async fn authorizes<'e>(
    executor: impl PgExecutor<'e>,
    project: Uuid,
    repository: &GitTarget,
    origin: Origin,
    head: &str,
    retained: Uuid,
) -> sqlx::Result<bool> {
    if retained != handle(repository, head) {
        return Ok(false);
    }
    Ok(load(executor, project, repository, origin.task)
        .await?
        .is_some_and(|base| base.origin == origin && base.head.as_deref() == Some(head)))
}
