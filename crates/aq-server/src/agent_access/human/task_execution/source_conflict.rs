//! Task 50bf8165: a source conflict of a delivery-held result that delivery itself did not
//! record. The retained head of the held result is compared with the latest synced main of
//! its project in central aq-git (`diff.patch`, retained head to main): a migration number
//! both use for different files is a conflict only a source change on the same task can
//! repair. `task.retry` then releases one integration replacement from the retained head
//! instead of rerunning delivery, which would only hold the same result again.
use crate::{AppState, error::AppError};
use aq_delivery::{
    commands::GitTarget,
    delivered_ancestry::{MigrationCollision, migration_collisions},
    diff_patch::{self, CommitRange, MAX_PATCH_BYTES},
    main_sync::{self, Scope},
};
use uuid::Uuid;

/// The refusal of a retry that asserted a source conflict which could not be checked.
pub(super) const UNVERIFIABLE: &str = "source_conflict_unverifiable";
/// The refusal of a retry that asserted a source conflict the latest synced main disproves.
pub(super) const NOT_FOUND: &str = "source_conflict_not_found";

/// A verified migration-number collision of the held result.
pub(super) struct Conflict {
    pub result: Uuid,
    /// The retained head of the held result.
    pub head: String,
    /// The latest synced main it was compared with.
    pub main: String,
    pub collisions: Vec<MigrationCollision>,
}
impl Conflict {
    /// One line naming every collision, for the override's recorded reason.
    pub fn summary(&self) -> String {
        let named: Vec<String> = (self.collisions.iter())
            .map(|c| {
                format!(
                    "migration number {:04}: {} on retained head {} is taken by {} on latest synced main {}",
                    c.number, c.head_path, self.head, c.main_path, self.main
                )
            })
            .collect();
        named.join("; ")
    }
}

pub(super) enum Verified {
    Conflict(Conflict),
    /// The comparison ran and found no collision.
    Absent,
    /// Why the comparison could not run.
    Unverifiable(&'static str),
}

/// The held result of the attempt that keeps `task` and the head delivery published for it.
async fn held(state: &AppState, task: Uuid) -> Result<Option<(Uuid, String, Uuid)>, AppError> {
    sqlx::query_as(
        "SELECT d.result_id,p.head,g.repository_id FROM delivery_decisions d
         JOIN profiled_result_heads h ON h.report_id=d.result_id
         JOIN execution_attempts a ON a.attempt_id=h.attempt_id
         JOIN delivery_pushed_results p ON p.report_id=d.result_id AND p.attempt_id=a.attempt_id
         JOIN delivery_git_grants g ON g.attempt_id=a.attempt_id
         WHERE d.task_id=$1 AND d.decision='held' AND a.task_id=d.task_id AND a.holds_task
           AND p.head IS NOT NULL",
    )
    .bind(task)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(crate::error::db)
}

/// The main the project's delivery merges into: the publication target, else the onboarded
/// default branch, else the one reference the project's main syncs follow.
async fn main_reference(
    state: &AppState,
    project: Uuid,
    publication: Option<&aq_delivery::PublicationPolicy>,
    git: &GitTarget,
) -> Result<Option<String>, AppError> {
    if let Some(p) = publication {
        return Ok(Some(p.target.clone()));
    }
    let pool = &state.store.pool;
    let onboarded = aq_delivery::commands::onboarded_target(pool, project, git.clone())
        .await
        .map_err(crate::error::db)?;
    if let Some(target) = onboarded {
        return Ok(Some(format!("refs/heads/{}", target.default_branch)));
    }
    let followed: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT reference FROM profiled_main_syncs
         WHERE project_id=$1 AND repository_id=$2 AND binding_generation=$3",
    )
    .bind(project)
    .bind(git.repository_id)
    .bind(i64::try_from(git.binding_generation).map_err(|_| AppError::Internal)?)
    .fetch_all(pool)
    .await
    .map_err(crate::error::db)?;
    Ok(match followed.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    })
}

/// Compare the retained head of `task`'s held result with the latest synced main.
pub(super) async fn verify(
    state: &AppState,
    project: Uuid,
    task: Uuid,
) -> Result<Verified, AppError> {
    use Verified::Unverifiable;
    let Some((result, head, repository)) = held(state, task).await? else {
        return Ok(Unverifiable("no held result with a published head"));
    };
    let Some(runtime) = state.source_retention.as_ref() else {
        return Ok(Unverifiable("central Git is not configured"));
    };
    let binding = crate::project_bindings::current(state, project)
        .await?
        .binding;
    if !binding.enabled || binding.repository_id != repository {
        return Ok(Unverifiable("the repository binding changed"));
    }
    let git = GitTarget {
        repository_id: repository,
        binding_generation: binding.repository_binding_generation,
    };
    let Some(reference) =
        main_reference(state, project, binding.publication.as_ref(), &git).await?
    else {
        return Ok(Unverifiable("no delivery target branch"));
    };
    let scope = Scope::new(project, repository, git.binding_generation, &reference);
    let Ok(Some(main)) = main_sync::latest(&state.store.pool, &scope).await else {
        return Ok(Unverifiable("no synced main"));
    };
    if main.head == head {
        return Ok(Verified::Absent);
    }
    let range = CommitRange {
        base: &head,
        target: &main.head,
    };
    let repository = diff_patch::Repository {
        repository_id: repository,
        binding_generation: git.binding_generation,
    };
    let socket = &runtime.config.git_socket;
    let patch = match diff_patch::read(socket, repository, range, MAX_PATCH_BYTES).await {
        Ok(patch) => patch,
        Err(error) => {
            tracing::info!(%task, %result, %head, main = %main.head, %error,
                "task.retry could not compare the retained head with the latest synced main");
            return Ok(Unverifiable(
                "central Git could not compare the retained head with main",
            ));
        }
    };
    Ok(match migration_collisions(&patch.bytes) {
        Ok(collisions) if collisions.is_empty() => Verified::Absent,
        Ok(collisions) => Verified::Conflict(Conflict {
            result,
            head,
            main: main.head,
            collisions,
        }),
        Err(why) => Unverifiable(why),
    })
}
