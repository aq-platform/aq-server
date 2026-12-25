//! Replacement of a proven-failed native attempt by a new attempt, session and
//! generation. A replacement is admitted only after stop proof, retained source
//! and quiescent effects; uncertain prior execution always blocks. Releasing the
//! predecessor's task claim is a durable, immutable owner record, never inferred.
use crate::{AppState, error::AppError};
use aq_admission::ArtifactRef;
pub use aq_profiled_state::replacement::*;
use aq_profiled_state::replacement_sql as sql;
pub use sql::{OWNER_QUESTION_PENDING, load_complete as load, predecessor_project_revision};
use uuid::Uuid;

mod admission;
pub(super) use admission::result_hold;

fn internal<E>(_: E) -> AppError {
    AppError::Internal
}
/// The task's retry budget ([`Limits::of`]): the limits of the selection policy its latest
/// attempt pinned, else the current Settings values. Nothing here is a server constant.
pub async fn limits(conn: &mut sqlx::PgConnection, priors: &[Prior]) -> Result<Limits, AppError> {
    let pinned = match latest(priors) {
        Some(attempt) => super::continuation_policy::pinned_policy(conn, attempt).await?,
        None => None,
    };
    let settings = (aq_role_settings::selection_defaults(conn).await).map_err(internal)?;
    Ok(Limits::of(pinned.as_ref(), &settings))
}

/// Whether `task`'s current retry-budget hold ends by its limit: its charged attempts are under
/// the current Setting `max_attempts`. Not when they already were under the value the hold was
/// recorded at: that hold is by a lower limit (an intelligence profile's own), which would
/// refuse the task again on every poll.
pub async fn under_retry_limit(pool: &sqlx::PgPool, task: Uuid) -> Result<bool, AppError> {
    let mut conn = pool.acquire().await.map_err(internal)?;
    let held_at = aq_machine_control::holds::retry_limit_held_at(&mut conn, task).await;
    let Some(held_at) = held_at.map_err(internal)? else {
        return Ok(false);
    };
    let counts = super::no_grant::attempt_counts_locked(&mut conn, task).await?;
    let priors = load(&mut conn, task, counts.started).await;
    let Some(priors) = priors.map_err(internal)? else {
        return Ok(false);
    };
    let charged = charged(&priors, &limits(&mut conn, &priors).await?).0;
    let settings = aq_role_settings::selection_defaults(&mut conn).await;
    let now = settings.map_err(internal)?.max_attempts;
    let held_at = held_at.unwrap_or_else(|| {
        i64::from(aq_profiles::roles::SelectionDefaults::default().max_attempts)
    });
    Ok(charged < now && i64::from(charged) >= held_at)
}

pub async fn assess_task(state: &AppState, task: Uuid, now: u64) -> Result<Assessment, AppError> {
    let mut conn = state
        .store
        .pool
        .acquire()
        .await
        .map_err(|_| AppError::Internal)?;
    assess_task_in(&mut conn, task, now).await
}
/// [`assess_task`] reading every fact on `conn` (a caller's transaction sees its own facts and
/// holds no second pool connection, #117 review).
pub async fn assess_task_in(
    conn: &mut sqlx::PgConnection,
    task: Uuid,
    now: u64,
) -> Result<Assessment, AppError> {
    if crate::checkpoint_feedback::recovery::blocks_replacement(conn, task).await? {
        return Ok(Assessment::Blocked(
            crate::checkpoint_feedback::recovery::BLOCKED,
        ));
    }
    let assessment = assess_checkpoint_continuation(conn, task, now).await?;
    // H5: a retained parked predecessor keeps its claim until its wait is ready.
    if let Some(r) = assessment.replacement()
        && r.needs_release
        && let Some(held) = crate::hibernation::claim_hold(conn, r.predecessor, now).await?
    {
        return Ok(Assessment::Blocked(held));
    }
    Ok(assessment)
}

/// The ordinary release and budget assessment before the checkpoint's own
/// decision to permit a continuation is recorded.
pub(crate) async fn assess_checkpoint_continuation(
    conn: &mut sqlx::PgConnection,
    task: Uuid,
    now: u64,
) -> Result<Assessment, AppError> {
    let assessment = assess_on(conn, task, now, assess, false).await?;
    // Fence scheduling admission while internal fresh/release assessments establish
    // the explicit owner command that ends a gate.
    if !matches!(assessment, Assessment::Blocked(_))
        && let Some(code) = aq_machine_control::holds::gate(conn, task)
            .await
            .map_err(internal)?
    {
        return Ok(Assessment::Blocked(code));
    }
    if matches!(
        assessment,
        Assessment::Replace(_) | Assessment::Blocked(aq_machine_control::fresh::UNPUBLISHED_HOLD)
    ) && super::local_integration::exhausted(conn, task).await?
    {
        return Ok(Assessment::Blocked(
            "retained_integration_attempt_exhausted",
        ));
    }
    if let Assessment::Replace(_) = assessment
        && let Some(held) =
            (aq_delivery::git_grant::held_gate(conn, task).await).map_err(internal)?
    {
        return Ok(Assessment::Blocked(held));
    }
    // X7c: a handoff successor whose candidate can never be ready is an owner hold, never a
    // start from the original base.
    if let Assessment::Replace(r) = &assessment
        && super::handoff::saved_work_unavailable(conn, task, r.predecessor).await?
    {
        return Ok(Assessment::Blocked(aq_machine_control::fresh::HANDOFF_HOLD));
    }
    // Task be0615fc: a replacement whose retained base is in neither central aq-git nor the
    // remote is an owner hold, never refused on every poll.
    if let Assessment::Replace(_) = &assessment
        && retained_source_unrecoverable(conn, task).await?
    {
        return Ok(Assessment::Blocked(aq_machine_control::fresh::SOURCE_HOLD));
    }
    Ok(assessment)
}

/// The offer path's last refusal of `task`'s replacement said its retained base can never be
/// recovered (`source_observation` with reason `retained_source_unrecoverable`): the base is not
/// held by its retention handle and neither central aq-git nor the predecessor's task branch on
/// the remote has it. The refusal is kept until an offer of the task is published, or an owner
/// fresh start removes it ([`clear_unrecoverable_source_in`]).
pub(crate) async fn retained_source_unrecoverable(
    conn: &mut sqlx::PgConnection,
    task: Uuid,
) -> Result<bool, AppError> {
    // task_offer_refusals arrived with migration 0134.
    let version: String =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_one(&mut *conn)
            .await
            .map_err(internal)?;
    if version.parse::<u32>().map_err(internal)? < 134 {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_offer_refusals WHERE task_id=$1
           AND refusal->>'code'='source_observation' AND refusal->>'reason'=$2)",
    )
    .bind(task)
    .bind(UNRECOVERABLE_SOURCE)
    .fetch_one(conn)
    .await
    .map_err(internal)
}
/// The serialized [`aq_role_settings::refusals::SourceFailure::RetainedSourceUnrecoverable`].
const UNRECOVERABLE_SOURCE: &str = "retained_source_unrecoverable";
/// The receipt type of an owner fresh start that ended an unrecoverable retained source; its id
/// is the released predecessor.
pub const UNRECOVERABLE_SOURCE_RECEIPT: &str = "unrecoverable_source";

/// An owner's fresh start ends the unrecoverable source refusal: the next attempt is a first
/// attempt from the project's current source.
async fn clear_unrecoverable_source_in(
    conn: &mut sqlx::PgConnection,
    task: Uuid,
) -> Result<(), AppError> {
    sqlx::query(
        "DELETE FROM task_offer_refusals WHERE task_id=$1
           AND refusal->>'code'='source_observation' AND refusal->>'reason'=$2",
    )
    .bind(task)
    .bind(UNRECOVERABLE_SOURCE)
    .execute(conn)
    .await
    .map_err(internal)?;
    Ok(())
}

/// The hold of a task whose independent delivery decision has a Graph
/// completion prepared or possibly dispatched.
pub const INDEPENDENT_DELIVERY_PENDING: &str = "independent_delivery_pending";
const INDEPENDENT_DELIVERY_FORMAT: u32 = 248;

async fn independent_delivery_pending(
    conn: &mut sqlx::PgConnection,
    task: Uuid,
) -> Result<bool, AppError> {
    // Poll also serves frozen historical stores. Only the migration that
    // introduced the decision can create an independent delivery hold.
    let version: String =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_one(&mut *conn)
            .await
            .map_err(internal)?;
    if version.parse::<u32>().map_err(internal)? < INDEPENDENT_DELIVERY_FORMAT {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM independent_delivery_decisions d
         JOIN profiled_auto_settlements s USING(report_id,attempt_id)
         WHERE d.task_id=$1 AND s.disposition IN ('prepared','possible'))",
    )
    .bind(task)
    .fetch_one(conn)
    .await
    .map_err(internal)
}

async fn assess_on(
    conn: &mut sqlx::PgConnection,
    task: Uuid,
    now: u64,
    decide: fn(&[Prior], &Limits, u64) -> Assessment,
    fresh: bool,
) -> Result<Assessment, AppError> {
    if sql::pending_owner_question(conn, task, None)
        .await
        .map_err(internal)?
        .is_some()
    {
        return Ok(Assessment::Blocked(OWNER_QUESTION_PENDING));
    }
    // Task 98fd1031: an independent delivery decision is completing the task
    // through its holder's claim; no replacement may start meanwhile.
    if independent_delivery_pending(conn, task).await? {
        return Ok(Assessment::Blocked(INDEPENDENT_DELIVERY_PENDING));
    }
    // H3 rung 5: a quarantined lineage is never replaced until an owner acts.
    if sql::lineage_quarantined(conn, task)
        .await
        .map_err(internal)?
    {
        return Ok(Assessment::Blocked("stall_quarantined"));
    }
    // D1: replacing an attempt with the same immutable export repeats a failed
    // legacy publication. That lineage needs a new source admission.
    if !fresh
        && sql::delivery_unpublished(conn, task)
            .await
            .map_err(internal)?
        && !super::local_integration::owner_retry_ready(conn, task).await?
    {
        return Ok(Assessment::Blocked(
            "replacement_after_unpublished_delivery_needs_new_source",
        ));
    }
    let counts = super::no_grant::attempt_counts_locked(conn, task).await?;
    if let Some(decided) = precheck(&counts) {
        return Ok(decided);
    }
    Ok(
        match load(conn, task, counts.started).await.map_err(internal)? {
            Some(priors) => decide(&priors, &limits(conn, &priors).await?, now),
            None => Assessment::Blocked("replacement_lineage_history_unknown"),
        },
    )
}

/// Assess replacement safety. The offer pipeline composes and selects against
/// current settings, and fences concurrent mutations when publishing the offer.
pub async fn assess_task_for_revision(
    state: &AppState,
    task: Uuid,
    now: u64,
    _project_revision: u64,
) -> Result<Assessment, AppError> {
    let assessment = assess_task(state, task, now).await?;
    if assessment
        .replacement()
        .is_some_and(Replacement::waiting_for_launch_release)
    {
        return Ok(Assessment::Blocked("closed_launch_settlement_pending"));
    }
    Ok(assessment)
}
/// The hold the offer path records for `task` ([`assess_task_for_revision`]), if any: why an
/// owner retry cannot simply release it.
pub async fn retry_hold(
    state: &AppState,
    task: Uuid,
    now: u64,
    revision: u64,
) -> Result<Option<&'static str>, AppError> {
    Ok(
        match assess_task_for_revision(state, task, now, revision).await? {
            Assessment::Blocked(code) if aq_machine_control::holds::is_hold(code) => Some(code),
            _ => None,
        },
    )
}

/// An owner's explicit retry overrides a limit hold or an acknowledged quarantine of `task` (owner decision
/// 2026-11-18) and assesses it again, in one transaction: the override is recorded only when
/// the task can then be offered, so it is never one the offer path would still refuse. Every
/// budget starts again; what happened to the task refuses as before.
pub async fn override_budget(
    state: &AppState,
    (project, task): (Uuid, Uuid),
    code: &'static str,
    mut o: aq_machine_control::holds::Override,
    project_revision: u64,
) -> Result<Assessment, AppError> {
    use aq_machine_control::holds;
    let at = (state.clock)();
    let now = u64::try_from(o.recorded_at_ms).map_err(internal)?;
    let mut tx = state.store.pool.begin().await.map_err(internal)?;
    // Explicit mutations keep their optimistic concurrency check. A stale
    // caller gets a conflict; scheduling never turns it into a task hold.
    if crate::project_bindings::current_locked(&mut tx, project)
        .await?
        .revision
        != project_revision
    {
        return Err(AppError::Conflict("project_revision_changed".into()));
    }
    let anchored = !o.attempt_id.is_nil();
    let known = (code != super::local_integration::ATTEMPT_CONFLICT || anchored)
        && holds::overridable(code)
        && holds::has_overrides(&mut tx).await.map_err(internal)?;
    let latest = if anchored {
        aq_machine_control::owner_retry::predecessor(&mut tx, task).await
    } else {
        holds::latest_attempt(&mut tx, task).await
    }
    .map_err(internal)?;
    let Some(attempt) = latest.filter(|_| known) else {
        return Ok(Assessment::Blocked(code));
    };
    if anchored && o.attempt_id != attempt {
        return Err(AppError::Conflict("retry predecessor changed".into()));
    }
    (o.attempt_id, o.hold_code) = (attempt, code.into());
    (holds::record_override(&mut tx, task, &o, at).await).map_err(internal)?;
    let again = assess_task_in(&mut tx, task, now).await?;
    if anchored
        && again
            .replacement()
            .is_some_and(|r| r.predecessor != attempt)
    {
        return Err(AppError::Conflict("retry predecessor changed".into()));
    }
    if !matches!(again, Assessment::Blocked(_)) {
        tx.commit().await.map_err(internal)?;
        tracing::info!(%task, hold = code, actor = o.actor, "owner overrode a retry hold; the task's budgets start again");
        holds::post_override(
            &state.store.pool,
            aq_task_comments::Thread {
                project_id: project,
                task_id: task,
            },
            &o,
            at,
        )
        .await;
    }
    Ok(again)
}

/// Releases the failed predecessor's task claim under the common node →
/// attempt/hot locks, after re-assessing the locked history. Idempotent.
pub async fn release(state: &AppState, task: Uuid, r: &Replacement) -> Result<(), AppError> {
    release_as(state, task, r, None, None).await
}
/// Verify stop, retention and effects before an owner starts a new source lineage.
pub async fn fresh_predecessor(
    state: &AppState,
    task: Uuid,
    now: u64,
) -> Result<Assessment, AppError> {
    let mut conn = state.store.pool.acquire().await.map_err(internal)?;
    assess_on(&mut conn, task, now, assess_for_fresh_start, true).await
}

/// The stamped owner must finish this release before normal scheduling can offer it.
pub(super) async fn pending_publication_owner(
    db: &mut sqlx::PgConnection,
    attempt: Uuid,
) -> Result<Option<Uuid>, AppError> {
    if !aq_machine_control::owner_retry::available(db)
        .await
        .map_err(internal)?
    {
        return Ok(None);
    }
    sqlx::query_scalar(
        "SELECT (s.evidence->>'owner_operation_id')::uuid
         FROM profiled_result_heads h JOIN profiled_auto_settlements s USING(report_id,attempt_id)
         WHERE h.attempt_id=$1 AND s.disposition='rework_required'
         AND s.reason IN ('branch_publication_rejected','failed_checkpoint_retained')
         AND NOT EXISTS(SELECT 1 FROM owner_task_retry_intents i
           WHERE i.operation_id=(s.evidence->>'owner_operation_id')::uuid
             AND i.predecessor=h.attempt_id AND i.released_at IS NOT NULL)",
    )
    .bind(attempt)
    .fetch_optional(db)
    .await
    .map_err(internal)
}

pub async fn release_as(
    state: &AppState,
    task: Uuid,
    replacement: &Replacement,
    fresh: Option<&aq_machine_control::fresh::FreshStart>,
    owner_operation: Option<Uuid>,
) -> Result<(), AppError> {
    release_counted(state, task, replacement, fresh, owner_operation)
        .await
        .map(|_| ())
}

/// [`release_as`], saying whether this call released the predecessor.
pub(crate) async fn release_counted(
    state: &AppState,
    task: Uuid,
    replacement: &Replacement,
    fresh: Option<&aq_machine_control::fresh::FreshStart>,
    owner_operation: Option<Uuid>,
) -> Result<bool, AppError> {
    let integration =
        match fresh.filter(|f| f.hold_code == aq_machine_control::fresh::UNPUBLISHED_HOLD) {
            Some(f) => {
                super::local_integration::prepare(state, replacement.predecessor, f.operation_id)
                    .await?
            }
            None => None,
        };
    let db = |_: sqlx::Error| AppError::Internal;
    let tx = state.store.pool.begin().await.map_err(db)?;
    release_in(
        state,
        tx,
        (task, replacement),
        fresh,
        owner_operation,
        integration,
    )
    .await
}

async fn release_in(
    state: &AppState,
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    (task, replacement): (Uuid, &Replacement),
    fresh: Option<&aq_machine_control::fresh::FreshStart>,
    owner_operation: Option<Uuid>,
    integration: Option<super::local_integration::Preparation>,
) -> Result<bool, AppError> {
    let db = |_: sqlx::Error| AppError::Internal;
    sql::lock_release(&mut tx, task, replacement.predecessor)
        .await
        .map_err(db)?;
    if sql::pending_owner_question(&mut tx, task, None)
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(AppError::Conflict(OWNER_QUESTION_PENDING.into()));
    }
    if crate::checkpoint_feedback::recovery::blocks_replacement(&mut tx, task).await? {
        return Err(AppError::Conflict(
            crate::checkpoint_feedback::recovery::BLOCKED.into(),
        ));
    }
    // A poll can have selected this replacement before the decision was recorded.
    if independent_delivery_pending(&mut tx, task).await? {
        return Err(AppError::Conflict(INDEPENDENT_DELIVERY_PENDING.into()));
    }
    if let Some(required) = pending_publication_owner(&mut tx, replacement.predecessor).await?
        && owner_operation != Some(required)
    {
        return Err(AppError::Conflict(
            "publication retry owner has not released the predecessor".into(),
        ));
    }
    let counts = super::no_grant::attempt_counts_locked(&mut tx, task).await?;
    let priors = load(&mut tx, task, counts.started)
        .await
        .map_err(internal)?
        .ok_or_else(|| AppError::Conflict("replacement history changed".into()))?;
    let now = u64::try_from((state.clock)().timestamp_millis())
        .ok()
        .filter(|n| *n > 0)
        .ok_or(AppError::Internal)?;
    let limits = limits(&mut tx, &priors).await?;
    let decision = if fresh.is_some() {
        assess_for_fresh_start
    } else {
        assess
    };
    let Assessment::Replace(locked) = decision(&priors, &limits, now) else {
        return Err(AppError::Conflict(
            "replacement no longer admissible".into(),
        ));
    };
    if let Some(f) = fresh
        && f.hold_code == aq_machine_control::fresh::HOLD
        && sql::predecessor_project_revision(&mut *tx, locked.predecessor)
            .await
            .map_err(internal)?
            == Some(f.project_revision)
    {
        return Err(AppError::Conflict(
            "predecessor already uses this binding".into(),
        ));
    }
    if fresh.is_some_and(|f| f.hold_code == aq_machine_control::fresh::UNPUBLISHED_HOLD)
        && !sql::delivery_unpublished(&mut tx, task)
            .await
            .map_err(internal)?
    {
        return Err(AppError::Conflict(
            "unpublished delivery hold changed".into(),
        ));
    }
    if fresh.is_some_and(|f| f.hold_code == aq_machine_control::fresh::HANDOFF_HOLD)
        && !super::handoff::saved_work_unavailable(&mut tx, task, locked.predecessor).await?
    {
        return Err(AppError::Conflict("handoff hold changed".into()));
    }
    if fresh.is_some_and(|f| f.hold_code == aq_machine_control::fresh::SOURCE_HOLD)
        && !retained_source_unrecoverable(&mut tx, task).await?
    {
        return Err(AppError::Conflict(
            "unrecoverable retained source hold changed".into(),
        ));
    }
    if locked.predecessor != replacement.predecessor
        || (owner_operation.is_some()
            && aq_machine_control::owner_retry::predecessor(&mut tx, task)
                .await
                .map_err(internal)?
                != Some(locked.predecessor))
    {
        return Err(AppError::Conflict("replacement predecessor changed".into()));
    }
    if fresh.is_none() && owner_operation.is_none() {
        if let Some(code) = aq_machine_control::holds::gate(&mut tx, task)
            .await
            .map_err(internal)?
        {
            return Err(AppError::Conflict(code.into()));
        }
        if let Some(code) = result_hold(&mut tx, task, Some(locked.predecessor)).await? {
            return Err(AppError::Conflict(code.into()));
        }
        if !locked.needs_release {
            return Ok(false);
        }
    }
    if locked.needs_release
        && crate::hibernation::claim_hold(&mut tx, locked.predecessor, now)
            .await?
            .is_some()
    {
        return Err(AppError::Conflict(
            "suspended predecessor keeps its task claim until its wait is ready".into(),
        ));
    }
    if let Some(plan) = &integration {
        super::local_integration::record(&mut tx, plan).await?;
    }
    if locked.needs_release {
        sql::record_release(&mut tx, task, &locked, now)
            .await
            .map_err(internal)?;
    }
    if let Some(f) = fresh {
        let at = (state.clock)();
        let recorded = aq_machine_control::fresh::record(
            &mut tx,
            aq_machine_control::fresh::ReleasedAttempt {
                task,
                released: locked.predecessor,
            },
            f,
            at,
        );
        recorded.await.map_err(internal)?;
        if f.hold_code == aq_machine_control::fresh::HANDOFF_HOLD {
            super::handoff::clear_hold_in(&mut tx, task).await?;
        }
        if f.hold_code == aq_machine_control::fresh::SOURCE_HOLD {
            clear_unrecoverable_source_in(&mut tx, task).await?;
        }
    }
    let created = if let Some(operation) = owner_operation {
        crate::agent_access::human::task_execution::record_retry_release(
            &mut tx,
            operation,
            task,
            locked.predecessor,
            locked.needs_release,
            (state.clock)(),
        )
        .await?
    } else {
        locked.needs_release
    };
    tx.commit().await.map_err(db)?;
    Ok(created)
}

/// Whether a replacement of `predecessor` observes the project's moving ref, as a new offer
/// does, instead of the predecessor's retained base: the predecessor was returned to update from
/// main or produced no changes, its retained export is of an earlier repository binding
/// generation ([`retained_binding_moved`]), or its base lacks the recorded merge of a satisfied
/// same-repository blocker of `context` (the task's Graph context). Otherwise the retained base,
/// and the work on it, is kept. An ancestry that cannot be read keeps it too, and so does a
/// project whose configured source is a fixed commit (no moving ref).
pub async fn fresh_base(
    state: &AppState,
    task: Uuid,
    predecessor: Uuid,
    context: &serde_json::Value,
) -> Result<bool, AppError> {
    use aq_delivery::main_sync::{MainFollower, OfferAncestry};
    use aq_role_settings::refusals::DeliveryAncestryWait;
    let pool = &state.store.pool;
    // A reasoned retained-integration retry resumes the retained task head.
    // It must not turn an unchanged result into a fresh-source admission.
    let mut conn = pool.acquire().await.map_err(internal)?;
    if super::local_integration::owner_retry_ready(&mut conn, task).await? {
        return Ok(false);
    }
    drop(conn);
    let row: Option<(bool, Vec<u8>)> = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM profiled_result_heads h JOIN delivery_decisions d ON d.result_id=h.report_id
           WHERE h.attempt_id=x.attempt_id AND d.decision='returned' AND d.update_from_main)
         OR EXISTS(SELECT 1 FROM profiled_result_heads h JOIN delivery_pushed_results p USING(attempt_id,report_id)
           JOIN delivery_git_grants g USING(attempt_id)
           WHERE h.attempt_id=x.attempt_id AND p.head=g.base AND (g.lease IS NULL OR g.lease=g.base)),
         e.request_bytes
         FROM profiled_launch_source_exports x JOIN profiled_source_exports e USING(operation_id) WHERE x.attempt_id=$1",
    )
    .bind(predecessor)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    let (Some((returned_or_unchanged, request)), Some(runtime)) = (row, &state.source_retention)
    else {
        return Ok(false);
    };
    let request: aq_profiled_state::source_export::Request =
        serde_json::from_slice(&request).map_err(internal)?;
    let moving = super::config::effective::project(state, pool, request.project_id)
        .await
        .map_err(internal)?
        .is_some_and(|p| matches!(p.source, aq_admission::SourceSelection::NamedRef { .. }));
    if !moving || returned_or_unchanged {
        return Ok(moving);
    }
    if retained_binding_moved(state, &request).await? {
        return Ok(true);
    }
    let repository = aq_delivery::commands::GitTarget {
        repository_id: request.repository_id,
        binding_generation: request.binding_generation,
    };
    let Ok(required) = OfferAncestry::load(pool, repository, task, context).await else {
        return Ok(false);
    };
    let clock = || u64::try_from((state.clock)().timestamp_millis()).unwrap_or(0);
    let follower = MainFollower::new(pool, &runtime.config.git_socket, clock);
    let checked = required.verify_or_refresh(&follower, &request.base.hex, None);
    Ok(matches!(
        checked.await,
        Err(DeliveryAncestryWait::MergeMissingFromBase { .. }
            | DeliveryAncestryWait::PrerequisiteNotDelivered { .. })
    ))
}

/// Task b56041f3 (27ccd63b, PR #784): whether the predecessor's retained export was taken under
/// another repository or binding generation than the project's current binding. Its retention
/// handle belongs to that generation, so the retained base cannot be re-pinned under the current
/// one. An enrolled replacement then observes the moving ref exactly as a first offer does (the
/// followed ref's retained main sync and its handle), and its Git grant leases the task branch,
/// so it still resumes from the retained task branch head. Before this, the offer path fell back
/// to an unenrolled observation of the configured ref (`source::observe_retained`): the remote's
/// current head checked against the project policy's static retention handle, which holds
/// neither, refused as `source_retained_object_mismatch` on every poll. A `refs.add` approval
/// raises the generation without changing anything else, so this is common.
async fn retained_binding_moved(
    state: &AppState,
    request: &aq_profiled_state::source_export::Request,
) -> Result<bool, AppError> {
    let binding = crate::project_bindings::current(state, request.project_id)
        .await?
        .binding;
    Ok(
        (binding.repository_id, binding.repository_binding_generation)
            != (request.repository_id, request.binding_generation),
    )
}

/// Read the immutable release receipt before selecting the predecessor's owned
/// export. A missing or mismatched release must never fall back to fresh source.
pub(crate) async fn retained_source_locked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    task: Uuid,
    predecessor: Uuid,
    receipt: &ArtifactRef,
) -> Result<super::source_exports::LinkedExport, AppError> {
    let digest: Option<String> = sqlx::query_scalar(
        "SELECT retained_source_receipt_digest FROM profiled_replacement_releases WHERE attempt_id=$1 AND task_id=$2 FOR SHARE",
    )
    .bind(predecessor)
    .bind(task)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| AppError::Internal)?;
    if digest.as_deref() != Some(receipt.digest.as_str()) {
        return Err(AppError::Conflict(
            "replacement retained source receipt changed or missing".into(),
        ));
    }
    super::source_exports::load_linked_locked(tx, predecessor).await
}

pub async fn retained_source(
    state: &AppState,
    task: Uuid,
    replacement: &Replacement,
) -> Result<super::source_exports::LinkedExport, AppError> {
    let mut tx = state
        .store
        .pool
        .begin()
        .await
        .map_err(|_| AppError::Internal)?;
    let linked = retained_source_locked(
        &mut tx,
        task,
        replacement.predecessor,
        &replacement.retained_source_receipt,
    )
    .await?;
    tx.commit().await.map_err(|_| AppError::Internal)?;
    Ok(linked)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_unrecoverable_source_refusal_reads_as_its_serialized_reason() {
        let reason = aq_role_settings::refusals::SourceFailure::RetainedSourceUnrecoverable;
        assert_eq!(serde_json::json!(reason), UNRECOVERABLE_SOURCE);
    }
    #[tokio::test]
    async fn replacement_sql_matches_migrated_schema() {
        let db = crate::test_support::TestDb::create().await;
        let store = db.store().await;
        // The task has no started attempts: the history query plans and runs.
        let mut conn = store.pool.acquire().await.unwrap();
        let none = load(&mut conn, Uuid::new_v4(), 0).await.unwrap();
        assert_eq!(none.map(|priors| priors.len()), Some(0));
        // The guard body plans against the real schema and refuses a release
        // for an attempt that does not exist, before any foreign key check.
        let digest = "a".repeat(64);
        let err = sqlx::query("INSERT INTO profiled_replacement_releases VALUES($1,$2,'failed_attempt_replacement',$3,$3,$3,1,1)")
            .bind(Uuid::new_v4())
            .bind(Uuid::new_v4())
            .bind(&digest)
            .execute(&store.pool)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("replacement release requires"), "{err}");
    }
}
