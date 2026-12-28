//! Verify a retained result on the exact synced main observed by an owner or
//! project supervisor. The two attempt types keep their existing settlement
//! owners. Both use the same Git ancestry and change preservation checks.
use super::*;
use crate::{error::AppError, profiled_execution::settlement::actor::ActorPin};
use aq_admission::outcome::ReviewRequirement;
use aq_delivery::{
    commands::GitTarget,
    delivered_ancestry::{KIND, Survival, survival},
    diff_patch::{self, CommitRange, MAX_PATCH_BYTES, PatchError, PathProof},
    local_integration::{self as ci, CiCommand},
    main_sync::{self, MainSync, Scope},
    source_checks::hex40,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod external;
mod granted;
mod retained;
pub use aq_delivery::retained_publication::MERGE_IN_FLIGHT;
pub(crate) use external::settle_external;
pub use granted::PUBLICATION_IN_FLIGHT;
pub(crate) use granted::fence_recovery_settlement;
pub(crate) use granted::recovery_candidate;
pub(in crate::profiled_execution::settlement) use retained::current_landing;
pub(crate) use retained::recovery_candidate as retained_recovery_candidate;

/// The owner's receipt: the exact original result it binds, the published main
/// SHA it observed and the CI commands executed on that tree.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub operation_id: Uuid,
    pub attempt_id: Uuid,
    pub assignment_generation: u64,
    pub original_head: String,
    pub published_head: String,
    pub commands: Vec<CiCommand>,
}
/// The exact report revision the receipt is for (from the scoped path).
pub struct Subject<'a> {
    pub project: Uuid,
    pub report: Uuid,
    pub revision: &'a str,
}

pub const NOT_IN_MAIN: &str = "original_head_not_in_published_main";
pub const CI_FAILED: &str = "published_head_ci_failed";
pub const REVERTED: &str = "delivered_change_reverted";
pub const UNVERIFIABLE: &str = "delivery_ancestry_unverifiable";
pub(crate) const PUBLISHED_HEAD_CHANGED: &str = "published_head is not the latest synced main";
pub(crate) const LANDING_CHANGED: &str = "delivery landing changed before the first Graph dispatch";
pub(crate) const SYNC_CHANGED: &str = "published main moved; observe the latest synced main";

fn refused(why: &str) -> AppError {
    AppError::Conflict(format!("delivery ancestry observation refused: {why}"))
}

enum Verdict {
    Delivered { patches: Value },
    Held(&'static str, Value),
}

pub(crate) async fn observe(
    state: &AppState,
    actor: &ActorPin,
    subject: &Subject<'_>,
    o: &Observation,
) -> Result<Value> {
    if o.operation_id.is_nil()
        || !hex40(&o.original_head)
        || !hex40(&o.published_head)
        || !ci::valid_commands(&o.commands)
    {
        return Err(AppError::BadRequest(
            "operation ID, exact heads and executed CI commands required".into(),
        ));
    }
    if crate::stall::followthrough::RECOVERY
        .try_with(|r| r.operation != o.operation_id || r.attempt != o.attempt_id)
        .unwrap_or(false)
    {
        return Err(refused(
            "the observation does not match the supervisor intent",
        ));
    }
    // One owner per report in this process, as for the D1 publication itself.
    let Some(_flight) = Flight::take(subject.report) else {
        return Err(AppError::Busy);
    };
    // The grant is frozen with the attempt; `bound` checks the attempt is the report's.
    if crate::profiled_execution::has_delivery_grant(&state.store.pool, o.attempt_id).await? {
        return granted::observe(state, actor, subject, o).await;
    }
    retained::observe(state, actor, subject, o).await
}

/// The receipt names this report's current head, attempt and assignment
/// generation; the refusal names the first precondition that differs.
fn bound(r: &results::RecordedResult, s: &Subject<'_>, o: &Observation) -> Result<()> {
    if r.spec.source.project_id != s.project {
        return Err(refused("the report is not a result of this project"));
    }
    let generation = Some(o.assignment_generation);
    match unbound(r, s.revision, o.attempt_id, generation) {
        Some(why) => Err(refused(&why)),
        None => Ok(()),
    }
}

async fn requires_human_review(
    tx: &mut sqlx::PgConnection,
    r: &results::RecordedResult,
) -> Result<bool> {
    if r.outcome.review == ReviewRequirement::HumanOwner {
        return Ok(true);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM review_subjects s JOIN human_decision_requests d USING(subject_digest)
                       WHERE s.report_id=$1 AND d.state='pending')",
    )
    .bind(r.report.report_id)
    .fetch_one(tx)
    .await
    .map_err(db)
}

/// Why a delivery receipt does not name the exact current result: the first
/// precondition that differs, with the expected and the supplied value. An
/// attempt's assignment generation is readable with `attempt.show` and in
/// `task.work`'s execution. `None`: the receipt names it exactly.
pub(crate) fn unbound(
    r: &results::RecordedResult,
    revision: &str,
    attempt: Uuid,
    generation: Option<u64>,
) -> Option<String> {
    let binding = &r.report.binding;
    let recorded = r.receipt.report_digest.as_str();
    if recorded != revision {
        return Some(format!(
            "revision {revision} is not the report's recorded revision {recorded}"
        ));
    }
    if !r.is_current_report_head {
        return Some(format!(
            "the report is not its attempt's current report: report {} superseded it",
            r.head_report_id
        ));
    }
    if binding.attempt_id != attempt {
        return Some(format!(
            "attempt_id {attempt} is not the report's attempt {}",
            binding.attempt_id
        ));
    }
    match generation {
        Some(supplied) if supplied != binding.assignment_generation => Some(format!(
            "assignment_generation {supplied} is not the attempt's assignment generation {} \
             (attempt.show and task.work show it)",
            binding.assignment_generation
        )),
        _ => None,
    }
}

async fn lock_operation(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    operation: Uuid,
) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 235))")
        .bind(operation.to_string())
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

async fn latest(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, scope: &Scope) -> Result<MainSync> {
    main_sync::latest(&mut **tx, scope)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(|| refused("no synced main"))
}

/// Verify exact-main CI and ancestry. When given a patch base, also check
/// whether the original change survived later edits.
async fn verify(
    state: &AppState,
    patch_base: Option<&str>,
    git: &GitTarget,
    o: &Observation,
) -> Result<Verdict> {
    if !ci::passed(&o.commands) {
        return Ok(Verdict::Held(CI_FAILED, Value::Null));
    }
    verify_change(state, patch_base, git, o).await
}

async fn verify_change(
    state: &AppState,
    patch_base: Option<&str>,
    git: &GitTarget,
    o: &Observation,
) -> Result<Verdict> {
    verify_history(
        state,
        patch_base,
        git,
        &o.original_head,
        &o.published_head,
        None,
    )
    .await
}

async fn verify_history(
    state: &AppState,
    patch_base: Option<&str>,
    git: &GitTarget,
    original_head: &str,
    published_head: &str,
    review: Option<&BTreeMap<String, String>>,
) -> Result<Verdict> {
    let socket = &state
        .source_retention
        .as_ref()
        .ok_or_else(|| AppError::UpdatesUnavailable("central Git is not configured".into()))?
        .config
        .git_socket;
    let contained = main_sync::commit_contains(socket, git, original_head, published_head).await;
    match contained {
        Ok(true) => {}
        Ok(false) => return Ok(Verdict::Held(NOT_IN_MAIN, Value::Null)),
        Err(_) => {
            return Err(AppError::UpdatesUnavailable(
                "central Git could not verify the retained head's ancestry".into(),
            ));
        }
    }
    match patch_base {
        Some(base) => {
            verify_survival(
                socket,
                git,
                base,
                original_head,
                original_head,
                published_head,
                review,
            )
            .await
        }
        None => Ok(Verdict::Delivered {
            patches: Value::Null,
        }),
    }
}

/// Judge the original patch against the edits since its integration commit.
///
/// Task e0930d7f: when main moved on by far more than one `diff.patch` serves
/// (aq-server PR 1090: a 0.7 MB retained change, then 672 commits and 48 MB
/// of later main), the later edits are read path-scoped over the original's
/// own paths and judged exactly as the full later patch would be. Only an
/// aq-git without path-scoped patches falls back to the exact tree-entry
/// proof. Every refusal names the path, or the read and what failed.
async fn verify_survival(
    socket: &std::path::Path,
    git: &GitTarget,
    base: &str,
    original_head: &str,
    integrated_head: &str,
    published_head: &str,
    review: Option<&BTreeMap<String, String>>,
) -> Result<Verdict> {
    let repository = diff_patch::Repository {
        repository_id: git.repository_id,
        binding_generation: git.binding_generation,
    };
    let range = CommitRange {
        base,
        target: original_head,
    };
    // For independent delivery, exact tree entries can prove the entire
    // change survived without materializing binary patches. Keep the normal
    // patch and overlap review for any inconclusive or contested comparison.
    if review.is_some_and(BTreeMap::is_empty)
        && let Ok(PathProof::Unchanged(proof)) =
            diff_patch::unchanged_paths(socket, repository, range, published_head).await
    {
        return Ok(Verdict::Delivered {
            patches: json!({"later_path_proof":proof}),
        });
    }
    let original = match diff_patch::read(socket, repository, range, MAX_PATCH_BYTES).await {
        Ok(original) => original,
        // Task 2c5918f3: the original itself is over the limit; judge it
        // path by path from the same base.
        Err(PatchError::LimitExceeded { .. }) if integrated_head == original_head => {
            return path_scoped(socket, git, base, original_head, published_head, review).await;
        }
        Err(error) => return unread("original", range, error),
    };
    let later_range = CommitRange {
        base: integrated_head,
        target: published_head,
    };
    let mut selection = None;
    let later = if integrated_head == published_head {
        None
    } else {
        match diff_patch::read(socket, repository, later_range, MAX_PATCH_BYTES).await {
            Ok(later) => Some(later),
            // More later history than one read serves: over the patch bound,
            // or a Git limit that aq-git refuses with its own code.
            Err(PatchError::LimitExceeded { .. } | PatchError::Refused { .. })
                if !original.bytes.is_empty() =>
            {
                let scoped =
                    diff_patch::later_on_original_paths(socket, repository, &original, later_range)
                        .await;
                match scoped {
                    Ok((later, digest)) => {
                        selection = Some(digest);
                        Some(later)
                    }
                    Err(
                        error @ (PatchError::Unsupported
                        | PatchError::LimitExceeded { .. }
                        | PatchError::Refused { .. }
                        | PatchError::Incomplete(_)),
                    ) => {
                        return path_proof(
                            socket,
                            repository,
                            range,
                            published_head,
                            &original,
                            &error,
                        )
                        .await;
                    }
                    Err(error) => return unread("later_paths", later_range, error),
                }
            }
            Err(error) => return unread("later", later_range, error),
        }
    };
    let later_bytes = later.as_ref().map_or(&[][..], |p| p.bytes.as_slice());
    // Only independent acceptance carries a review. Automatic settlement
    // always holds ambiguous edits, even when the paths are reviewable.
    let mut patches = json!({"original_sha256":original.sha256,"later_sha256":later.as_ref().map_or("",|p| p.sha256.as_str())});
    if let Some(selection) = selection {
        patches["later_paths_selection_sha256"] = json!(selection);
    }
    match survival(&original.bytes, later_bytes) {
        Survival::Intact => {}
        Survival::Reverted { path } => {
            return Ok(Verdict::Held(REVERTED, json!({"path":path})));
        }
        Survival::Unverifiable { path, why } => {
            let Some(evidence) = review else {
                return Ok(Verdict::Held(UNVERIFIABLE, json!({"path":path,"why":why})));
            };
            let Ok(paths) =
                aq_delivery::delivered_ancestry::reviewable_overlaps(&original.bytes, later_bytes)
            else {
                return Ok(Verdict::Held(UNVERIFIABLE, json!({"path":path,"why":why})));
            };
            if paths.len() != evidence.len()
                || paths.iter().any(|p| !evidence.contains_key(&p.path))
            {
                return Ok(Verdict::Held(
                    UNVERIFIABLE,
                    json!({
                        "action":"Review the later edits against the criteria. If preserved, supply reviewed_paths for exactly these paths to result.delivery.independent.accept",
                        "overlaps":paths
                    }),
                ));
            }
            patches["reviewed_paths"] = json!(evidence);
        }
    }
    Ok(Verdict::Delivered { patches })
}

/// A patch read that cannot decide survival: unavailable Git is retried by
/// the caller, anything else holds with the read, its commits and the exact
/// failure.
fn unread(read: &str, range: CommitRange<'_>, error: PatchError) -> Result<Verdict> {
    if error == PatchError::Unavailable {
        return Err(AppError::UpdatesUnavailable(
            "central Git could not read the original or later patch".into(),
        ));
    }
    Ok(Verdict::Held(
        UNVERIFIABLE,
        json!({"read":read,"base":range.base,"target":range.target,"why":error.to_string()}),
    ))
}

/// Exact tree entries of every original path on published main: the proof
/// for an aq-git that cannot serve the later edits path-scoped. `scoped`
/// says why that read failed, and is named with any refusal.
async fn path_proof(
    socket: &std::path::Path,
    repository: diff_patch::Repository,
    range: CommitRange<'_>,
    published_head: &str,
    original: &diff_patch::Patch,
    scoped: &PatchError,
) -> Result<Verdict> {
    // The full later read was served before, so only the path-scoped
    // operation can be missing.
    let scoped = match scoped {
        PatchError::Unsupported => "aq-git does not offer diff.patch.paths".to_owned(),
        error => error.to_string(),
    };
    match diff_patch::unchanged_paths(socket, repository, range, published_head).await {
        Ok(PathProof::Unchanged(proof)) => Ok(Verdict::Delivered {
            patches: json!({"original_sha256":original.sha256,"later_path_proof":proof}),
        }),
        Ok(PathProof::Changed { path }) => Ok(Verdict::Held(
            UNVERIFIABLE,
            json!({"path":path,"why":"an original path changed on published main",
                "later_paths":scoped}),
        )),
        Err(PatchError::Unavailable) => Err(AppError::UpdatesUnavailable(
            "central Git could not verify the changed paths on published main".into(),
        )),
        Err(error) => Ok(Verdict::Held(
            UNVERIFIABLE,
            json!({"read":"original_paths","base":range.base,"target":range.target,
                "why":error.to_string(),"later_paths":scoped}),
        )),
    }
}

/// [`verify_survival`] for an original patch over the `diff.patch` limit:
/// both patches read path by path ([`aq_delivery::external_merge::bounded`]),
/// a path that cannot be verified named in the refusal. A reviewed overlap
/// needs the whole patches, so a review is refused here.
async fn path_scoped(
    socket: &std::path::Path,
    git: &GitTarget,
    base: &str,
    original_head: &str,
    published_head: &str,
    review: Option<&BTreeMap<String, String>>,
) -> Result<Verdict> {
    use aq_delivery::external_merge::{CentralLineage, bounded};
    if review.is_some_and(|r| !r.is_empty()) {
        let why = "a review needs the whole original patch, which exceeds the patch limit";
        return Ok(Verdict::Held(UNVERIFIABLE, json!({"why":why})));
    }
    let lineage = CentralLineage {
        socket,
        git: git.clone(),
    };
    let judged = bounded::judge(&lineage, base, original_head, published_head, false).await;
    Ok(match judged {
        Ok(Ok(proven)) => Verdict::Delivered {
            patches: json!({"original_path_scoped":proven.evidence}),
        },
        Ok(Err(bounded::Refused::Reverted { path })) => {
            Verdict::Held(REVERTED, json!({"path":path}))
        }
        Ok(Err(bounded::Refused::Unverifiable { path, why })) => {
            Verdict::Held(UNVERIFIABLE, json!({"path":path,"why":why}))
        }
        Err(PatchError::Unavailable) => {
            return Err(AppError::UpdatesUnavailable(
                "central Git could not read the original or later patch".into(),
            ));
        }
        Err(e) => Verdict::Held(UNVERIFIABLE, json!(e.to_string())),
    })
}

/// Task 98fd1031: whether the independently delivered change `base..head`
/// reached `published` main and survived the edits after it, with the same
/// central Git reads and survival judgement as an ancestry receipt. The base
/// must be a strict ancestor of the head, so the change is a real range of
/// the bound repository's history. `Err((reason, detail))`: it did not, or it
/// cannot be verified; nothing is recorded.
pub(crate) async fn verify_delivered_change(
    state: &AppState,
    git: &GitTarget,
    (base, head, published): (&str, &str, &str),
    review: &BTreeMap<String, String>,
) -> Result<std::result::Result<Value, (&'static str, Value)>> {
    let socket = &state
        .source_retention
        .as_ref()
        .ok_or_else(|| AppError::UpdatesUnavailable("central Git is not configured".into()))?
        .config
        .git_socket;
    match main_sync::commit_contains(socket, git, base, head).await {
        Ok(true) => {}
        Ok(false) => {
            return Ok(Err((
                UNVERIFIABLE,
                json!("the delivered base is not an ancestor of the delivered head"),
            )));
        }
        Err(_) => {
            return Err(AppError::UpdatesUnavailable(
                "central Git could not verify the delivered change's ancestry".into(),
            ));
        }
    }
    // Main fast-forwarded to the delivered head itself: nothing came later.
    let verdict = if head == published {
        verify_survival(socket, git, base, head, head, published, Some(review)).await?
    } else {
        verify_history(state, Some(base), git, head, published, Some(review)).await?
    };
    Ok(match verdict {
        Verdict::Delivered { ref patches }
            if !review.is_empty() && patches.get("reviewed_paths").is_none() =>
        {
            Err((
                UNVERIFIABLE,
                json!("no reviewed_paths expected for this change"),
            ))
        }
        Verdict::Delivered { patches } => Ok(patches),
        Verdict::Held(reason, detail) => Err((reason, detail)),
    })
}

/// The protected main scope of `r`'s project binding, read under its lock.
pub(crate) async fn delivery_scope_locked(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    r: &results::RecordedResult,
) -> Result<Scope> {
    granted::locked_scope(state, tx, r, r.spec.lifecycle.project_id).await
}
