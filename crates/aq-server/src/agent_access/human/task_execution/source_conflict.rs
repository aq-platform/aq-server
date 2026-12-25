//! Task 50bf8165: a source conflict of a delivery-held result that delivery itself did not
//! record. The retained head of the held result is compared with the latest synced main of
//! its project in central aq-git (`diff.patch`, retained head to main): a migration number
//! both use for different files is a conflict only a source change on the same task can
//! repair. `task.retry` then releases one integration replacement from the retained head
//! instead of rerunning delivery, which would only hold the same result again.
//!
//! Task a0e401db (27ccd63b, PR #784, held on `publish_conflict`): two gaps made the check
//! refuse a real conflict as unverifiable. A pull request conflict delivery recorded on the
//! exact retained head was read only for the hold reasons `held_report` reconciles, never for
//! `publish_conflict`; it is now read for any held result. And a retained head far behind main
//! has a patch larger than `diff.patch` serves (about 189 MB from a 0298-era head), so central
//! Git refused with `limit_exceeded`; the two migration directory listings are then compared
//! instead. A refusal names the evidence that was missing ([`Missing`]).
use crate::{AppState, error::AppError};
use aq_delivery::{
    commands::GitTarget,
    delivered_ancestry::{MigrationCollision, catalog_collisions, migration_collisions},
    diff_patch::{self, CommitRange, MAX_PATCH_BYTES, PatchError},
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

/// Evidence a refused source conflict lacked, named on the refusal as a blocking reference
/// of type [`MISSING_EVIDENCE`] with [`Missing::code`] as its id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Missing {
    /// No held result of the attempt that keeps the task has a published head.
    HeldResult,
    /// Delivery recorded no pull request conflict on the held result's retained head.
    RecordedConflict,
    /// Central Git is not configured on this server.
    CentralGit,
    /// The project's repository binding is disabled or names another repository.
    Binding,
    /// The project's main syncs follow several references and no publication target or
    /// onboarded default branch names one.
    DeliveryTarget,
    /// No main sync was recorded for the delivery target branch (or for any reference).
    SyncedMain,
    /// Neither the patch nor the migration directory listings of the retained head and main
    /// could be read from central Git.
    MigrationCatalog,
}
/// The blocking reference type naming one piece of missing evidence.
pub(super) const MISSING_EVIDENCE: &str = "source_conflict_missing_evidence";
impl Missing {
    pub fn code(self) -> &'static str {
        match self {
            Self::HeldResult => "no_held_published_result",
            Self::RecordedConflict => "no_recorded_conflict",
            Self::CentralGit => "central_git_not_configured",
            Self::Binding => "repository_binding_changed",
            Self::DeliveryTarget => "no_delivery_target_branch",
            Self::SyncedMain => "main_not_synced",
            Self::MigrationCatalog => "migration_catalog_unreadable",
        }
    }
}

/// A pull request conflict delivery recorded on the held result's exact retained head.
pub(super) struct Recorded {
    pub result: Uuid,
    /// The retained head of the held result.
    pub head: String,
    /// The delivery operation that answered `conflict` for it.
    pub operation: Uuid,
}

pub(super) enum Verified {
    /// Delivery recorded a pull request conflict on the held result's exact retained head
    /// ([`aq_delivery::git_grant::source_conflict`]), whatever it held the result for.
    Recorded(Recorded),
    Conflict(Conflict),
    /// The comparison ran and found no collision.
    Absent,
    /// The evidence that was missing: [`Missing::RecordedConflict`] first once a held result
    /// was found, then why the comparison could not run.
    Unverifiable(Vec<Missing>, &'static str),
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
/// default branch, else the one reference the project's main syncs follow. Without any of
/// them main was never synced ([`Missing::SyncedMain`]); several followed references name no
/// one target ([`Missing::DeliveryTarget`]).
async fn main_reference(
    state: &AppState,
    project: Uuid,
    publication: Option<&aq_delivery::PublicationPolicy>,
    git: &GitTarget,
) -> Result<std::result::Result<String, Missing>, AppError> {
    if let Some(p) = publication {
        return Ok(Ok(p.target.clone()));
    }
    let pool = &state.store.pool;
    let onboarded = aq_delivery::commands::onboarded_target(pool, project, git.clone())
        .await
        .map_err(crate::error::db)?;
    if let Some(target) = onboarded {
        return Ok(Ok(format!("refs/heads/{}", target.default_branch)));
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
        [one] => Ok(one.clone()),
        [] => Err(Missing::SyncedMain),
        _ => Err(Missing::DeliveryTarget),
    })
}

/// Whether delivery recorded a pull request conflict for `task`'s held result, else compare
/// its retained head with the latest synced main.
pub(super) async fn verify(
    state: &AppState,
    project: Uuid,
    task: Uuid,
) -> Result<Verified, AppError> {
    let Some((result, head, repository)) = held(state, task).await? else {
        return Ok(Verified::Unverifiable(
            vec![Missing::HeldResult],
            "no held result with a published head",
        ));
    };
    let pool = &state.store.pool;
    let recorded = aq_delivery::git_grant::source_conflict_operation(pool, task, result)
        .await
        .map_err(crate::error::db)?;
    if let Some(operation) = recorded {
        return Ok(Verified::Recorded(Recorded {
            result,
            head,
            operation,
        }));
    }
    Ok(
        match compare(state, project, task, (result, head, repository)).await? {
            Err((missing, why)) => {
                Verified::Unverifiable(vec![Missing::RecordedConflict, missing], why)
            }
            Ok(verified) => verified,
        },
    )
}

type Unverified = (Missing, &'static str);

/// Compare the retained head of `task`'s held result with the latest synced main.
async fn compare(
    state: &AppState,
    project: Uuid,
    task: Uuid,
    (result, head, repository): (Uuid, String, Uuid),
) -> Result<std::result::Result<Verified, Unverified>, AppError> {
    let Some(runtime) = state.source_retention.as_ref() else {
        return Ok(Err((Missing::CentralGit, "central Git is not configured")));
    };
    let binding = crate::project_bindings::current(state, project)
        .await?
        .binding;
    if !binding.enabled || binding.repository_id != repository {
        return Ok(Err((Missing::Binding, "the repository binding changed")));
    }
    let git = GitTarget {
        repository_id: repository,
        binding_generation: binding.repository_binding_generation,
    };
    let reference = match main_reference(state, project, binding.publication.as_ref(), &git).await?
    {
        Ok(reference) => reference,
        Err(Missing::SyncedMain) => return Ok(Err((Missing::SyncedMain, "no synced main"))),
        Err(missing) => return Ok(Err((missing, "no single delivery target branch"))),
    };
    let scope = Scope::new(project, repository, git.binding_generation, &reference);
    let Ok(Some(main)) = main_sync::latest(&state.store.pool, &scope).await else {
        return Ok(Err((Missing::SyncedMain, "no synced main")));
    };
    if main.head == head {
        return Ok(Ok(Verified::Absent));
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
    let unreadable = |why| Err((Missing::MigrationCatalog, why));
    let collisions = match diff_patch::read(socket, repository, range, MAX_PATCH_BYTES).await {
        Ok(patch) => match migration_collisions(&patch.bytes) {
            Ok(collisions) => collisions,
            Err(why) => return Ok(unreadable(why)),
        },
        // A retained head far behind main: compare the two migration listings instead.
        Err(PatchError::LimitExceeded { limit }) => {
            let listing = |commit| diff_patch::migration_catalog(socket, repository, commit);
            match (listing(&head).await, listing(&main.head).await) {
                (Ok(on_head), Ok(on_main)) => catalog_collisions(&on_head, &on_main),
                (Err(error), _) | (_, Err(error)) => {
                    tracing::info!(%task, %result, %head, main = %main.head, limit, %error,
                        "task.retry could not read the migration listings of the retained head and main");
                    return Ok(unreadable(
                        "central Git could not list the migrations of the retained head and main",
                    ));
                }
            }
        }
        Err(error) => {
            tracing::info!(%task, %result, %head, main = %main.head, %error,
                "task.retry could not compare the retained head with the latest synced main");
            return Ok(unreadable(
                "central Git could not compare the retained head with main",
            ));
        }
    };
    Ok(Ok(if collisions.is_empty() {
        Verified::Absent
    } else {
        Verified::Conflict(Conflict {
            result,
            head,
            main: main.head,
            collisions,
        })
    }))
}
