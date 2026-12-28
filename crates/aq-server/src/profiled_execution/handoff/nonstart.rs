//! A handoff predecessor proven never started (its stop is `not_started` with a
//! launch-closure or never-started receipt) records no result and never will.
//! Its successor inherits the most recent retained result of an earlier
//! generation of the task; without one, an owner `task.retry` settles the
//! predecessor and the successor starts from its retained source, which it
//! never changed. Either outcome is one row of `handoff_nonstart_receipts`.
use super::{SavedSource, internal};
use crate::{AppState, error::AppError};
use uuid::Uuid;

/// The reason a successor is held when its never-started predecessor has no
/// earlier retained result to inherit.
pub(super) const NOT_STARTED: &str = "predecessor_not_started";
/// The receipt type of an owner retry that settled a never-started predecessor.
pub const SETTLEMENT: &str = "handoff_nonstart_settlement";
/// Earlier results the successor considers, most recent first.
const EARLIER_LIMIT: i64 = 16;
const GENERATION: &str = "COALESCE((state#>>'{offer,binding,assignment_generation}')::BIGINT,(state#>>'{offer,attempt,generation}')::BIGINT)";

pub(super) enum Nonstart {
    /// The predecessor is not proven never started: its result is still owed.
    Started,
    /// An owner retry settled it: the successor starts from its retained source.
    Settled,
    /// Never started and nothing earlier is retained: an owner retry settles it.
    NothingEarlier,
    Inherit(Box<SavedSource>),
}

/// Called only for a predecessor without a result head.
pub(super) async fn resolve(
    state: &AppState,
    task: Uuid,
    predecessor: Uuid,
) -> Result<Nonstart, AppError> {
    let pool = &state.store.pool;
    if !proven_nonstart(pool, task, predecessor).await? {
        return Ok(Nonstart::Started);
    }
    if settled(pool, predecessor).await? {
        return Ok(Nonstart::Settled);
    }
    Ok(match earlier_retained(state, task, predecessor).await? {
        Some(saved) => Nonstart::Inherit(Box::new(saved)),
        None => Nonstart::NothingEarlier,
    })
}

async fn proven_nonstart(
    pool: &sqlx::PgPool,
    task: Uuid,
    predecessor: Uuid,
) -> Result<bool, AppError> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
           WHERE a.attempt_id=$1 AND a.task_id=$2 AND h.state->>'status'='finished'
             AND h.state#>>'{stop,kind}'='not_started'
             AND (starts_with(h.state#>>'{stop,receipt,id}',$3)
               OR starts_with(h.state#>>'{stop,receipt,id}','aq.launch-closure/'))
             AND NOT EXISTS(SELECT 1 FROM profiled_result_heads r WHERE r.attempt_id=a.attempt_id))",
    )
    .bind(predecessor)
    .bind(task)
    .bind(aq_machine_control::lapse::RECEIPT)
    .fetch_one(pool)
    .await
    .map_err(internal)
}

async fn settled(pool: &sqlx::PgPool, predecessor: Uuid) -> Result<bool, AppError> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM handoff_nonstart_receipts
           WHERE predecessor_id=$1 AND outcome='owner_settled')",
    )
    .bind(predecessor)
    .fetch_one(pool)
    .await
    .map_err(internal)
}

/// The most recent result of an earlier generation of `task` whose saved
/// source is centrally retained, with the attempt that recorded it.
async fn earlier_retained(
    state: &AppState,
    task: Uuid,
    predecessor: Uuid,
) -> Result<Option<SavedSource>, AppError> {
    let pool = &state.store.pool;
    let earlier: Vec<(Uuid, Uuid)> = sqlx::query_as(&format!(
        "SELECT a.attempt_id, r.report_id
           FROM execution_attempts a JOIN profiled_result_heads r USING(attempt_id),
                execution_attempts p
          WHERE p.attempt_id=$2 AND p.task_id=$1 AND a.task_id=$1 AND a.attempt_id<>p.attempt_id
            AND {a} < {p}
          ORDER BY {a} DESC, a.attempt_id DESC LIMIT $3",
        a = GENERATION.replace("state", "a.state"),
        p = GENERATION.replace("state", "p.state"),
    ))
    .bind(task)
    .bind(predecessor)
    .bind(EARLIER_LIMIT)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    for (attempt, report) in earlier {
        let mut tx = pool.begin().await.map_err(internal)?;
        let record =
            crate::profiled_execution::results::load_locked(state, &mut tx, report).await?;
        let source = crate::source_retention::first_confirmed_locked(&mut tx, &record)
            .await?
            .map(|(operation, _)| operation);
        tx.rollback().await.map_err(internal)?;
        if let (Some(source), true) = (source, record.spec.task.task_id == task) {
            return Ok(Some(SavedSource {
                record,
                source,
                inherited_from: Some(attempt),
            }));
        }
    }
    Ok(None)
}

/// Receipt of the successor's inheritance, written once the candidate is ready.
pub(super) async fn record_inherited(
    state: &AppState,
    (task, predecessor): (Uuid, Uuid),
    saved: &SavedSource,
    candidate: Uuid,
) -> Result<(), AppError> {
    let Some(attempt) = saved.inherited_from else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO handoff_nonstart_receipts(predecessor_id,task_id,outcome,inherited_attempt_id,
           inherited_report_id,source_operation_id,candidate_operation_id,recorded_at)
         VALUES($1,$2,'inherited',$3,$4,$5,$6,$7) ON CONFLICT(predecessor_id) DO NOTHING",
    )
    .bind(predecessor)
    .bind(task)
    .bind(attempt)
    .bind(saved.record.report.report_id)
    .bind(saved.source)
    .bind(candidate)
    .bind((state.clock)())
    .execute(&state.store.pool)
    .await
    .map_err(internal)?;
    tracing::info!(%task, %predecessor, inherited = %attempt, report = %saved.record.report.report_id,
        "never-started handoff predecessor: the successor inherits an earlier retained result");
    Ok(())
}

/// The owner's `task.retry` recovery for a successor held with
/// [`NOT_STARTED`]: records that `predecessor` never started and left nothing
/// to inherit, so the successor starts from its retained source. True when
/// that settlement is on record (now or before); false when it does not apply.
pub async fn settle(
    state: &AppState,
    task: Uuid,
    predecessor: Uuid,
    operation: Uuid,
) -> Result<bool, AppError> {
    let pool = &state.store.pool;
    {
        let mut conn = pool.acquire().await.map_err(internal)?;
        if !aq_machine_control::has_format(&mut conn).await?
            || aq_machine_control::handoff_of(&mut conn, predecessor)
                .await?
                .is_none()
        {
            return Ok(false);
        }
    }
    match resolve(state, task, predecessor).await? {
        Nonstart::Settled => return Ok(true),
        Nonstart::NothingEarlier => {}
        Nonstart::Started | Nonstart::Inherit(_) => return Ok(false),
    }
    sqlx::query(
        "INSERT INTO handoff_nonstart_receipts(predecessor_id,task_id,outcome,owner_operation_id,recorded_at)
         VALUES($1,$2,'owner_settled',$3,$4) ON CONFLICT(predecessor_id) DO NOTHING",
    )
    .bind(predecessor)
    .bind(task)
    .bind(operation)
    .bind((state.clock)())
    .execute(pool)
    .await
    .map_err(internal)?;
    super::release_hold(state, task).await;
    settled(pool, predecessor).await
}

/// Whether `operation` (an owner retry) settled the never-started `predecessor`.
pub async fn settled_by(
    conn: &mut sqlx::PgConnection,
    predecessor: Uuid,
    operation: Uuid,
) -> Result<bool, AppError> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM handoff_nonstart_receipts
           WHERE predecessor_id=$1 AND outcome='owner_settled' AND owner_operation_id=$2)",
    )
    .bind(predecessor)
    .bind(operation)
    .fetch_one(conn)
    .await
    .map_err(internal)
}
