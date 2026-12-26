//! The server's verified stop of an attempt whose node rebooted.
//!
//! An attempt launched on boot A whose node now runs boot B cannot still be
//! running once B's fresh slot report no longer holds its slot and that slot
//! was released (by `worker.slot.release` on a newer boot, or by the worker's
//! own verified held-slot stop diagnosis). Boot A never reports again, so
//! before this owner the attempt stayed `cancelling` with stop `running`,
//! `attempt.abandon` was refused and the task was held behind `verify_stop`.
//!
//! The evidence is read by [`aq_machine_control::lost::reboot`]. This owner
//! records it as a lost-attempt release (proof kind `reboot_slot_release`,
//! reason `lost_after_reboot`, not charged): the hot stop becomes `stopped`
//! with a receipt citing the old boot, the new boot and the release, which
//! every compute and stop guard already accepts. Effects and source are left
//! to [`super::stopped_settlement`], which reconciles them from what AQ holds
//! (a retained checkpoint, the task branch, or the input export), so B4 starts
//! a successor from the last retained result or `attempt.abandon` is accepted.
use super::closure::settlement::reference;
use crate::{
    AppState,
    error::AppError,
    execution::{
        authority::hot::HotState,
        profiled::{Status, Stop},
    },
};
use aq_admission::LaunchBinding;
use aq_machine_control::lost::reboot::{self, Evidence, Gap};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;

const PAGE: i64 = 16;

/// What one proof attempt did.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The stop was recorded now; the receipt names the release record.
    Recorded { receipt_digest: String },
    /// Not an attempt with an unproven stop (or already proven).
    NotApplicable,
    /// The stop cannot be proven yet: the exact missing evidence.
    Missing(Gap),
}

fn db(error: sqlx::Error) -> AppError {
    tracing::debug!(%error, "reboot stop storage failure");
    AppError::UpdatesUnavailable("reboot stop proof unavailable".into())
}
fn mc(error: aq_machine_control::Error) -> AppError {
    crate::machine_api::mapped(error)
}

/// The current reboot-stop evidence of `attempt` without recording anything:
/// `None` when the attempt has nothing to prove.
pub async fn inspect(state: &AppState, attempt: Uuid) -> Result<Option<Evidence>, AppError> {
    let now = u64::try_from((state.clock)().timestamp_millis()).map_err(|_| AppError::Internal)?;
    let mut conn = state.store.pool.acquire().await.map_err(db)?;
    reboot::evidence(&mut conn, attempt, now).await.map_err(mc)
}

/// Proves and records the stop of `attempt` when the reboot evidence is complete.
pub async fn prove(state: &AppState, attempt: Uuid) -> Result<Outcome, AppError> {
    let node: Option<Uuid> = sqlx::query_scalar(
        "SELECT node_id FROM execution_attempts WHERE attempt_id=$1 AND kind='profiled_v1'",
    )
    .bind(attempt)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(db)?;
    let Some(node) = node else {
        return Ok(Outcome::NotApplicable);
    };
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    for sql in [
        "SET LOCAL lock_timeout='2s'",
        "SET LOCAL statement_timeout='4s'",
    ] {
        sqlx::query(sql).execute(&mut *tx).await.map_err(db)?;
    }
    // The held-slot receipt order: allocation, credential, attempt, then the
    // slot report, which stays pinned until the stop is recorded.
    aq_machine_control::allocation::lock(&mut tx, node)
        .await
        .map_err(mc)?;
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR KEY SHARE")
        .bind(node)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
    let row = sqlx::query(
        "SELECT a.node_id,a.state->'offer'->'binding' AS binding,h.state
         FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         WHERE a.attempt_id=$1 FOR UPDATE OF a,h",
    )
    .bind(attempt)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if row.get::<Uuid, _>("node_id") != node {
        return Ok(Outcome::NotApplicable);
    }
    sqlx::query("SELECT node_id FROM node_machine_reports WHERE node_id=$1 FOR SHARE")
        .bind(node)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
    let now_at = (state.clock)();
    let now = u64::try_from(now_at.timestamp_millis()).map_err(|_| AppError::Internal)?;
    let proof = match reboot::evidence(&mut tx, attempt, now).await.map_err(mc)? {
        None => return Ok(Outcome::NotApplicable),
        Some(Evidence::Missing(gap)) => return Ok(Outcome::Missing(gap)),
        Some(Evidence::Proven(proof)) => proof,
    };
    let binding: LaunchBinding =
        serde_json::from_value(row.get::<Value, _>("binding")).map_err(|_| AppError::Internal)?;
    let mut hot: HotState =
        serde_json::from_value(row.get::<Value, _>("state")).map_err(|_| AppError::Internal)?;
    if binding.attempt_id != attempt
        || !matches!(hot.status, Status::Granted | Status::Cancelling)
        || !matches!(hot.stop, Stop::Running | Stop::Unknown)
    {
        return Ok(Outcome::NotApplicable);
    }
    // The same receipt identity as a node's own lost-attempt release, which
    // the stop projection, compute and incarnation guards accept.
    let stop = reference(
        format!("aq.lost-attempt-release/{attempt}"),
        &reboot::record_of(&proof),
    )?;
    reboot::record(&mut tx, &proof, stop.digest.as_str(), now_at)
        .await
        .map_err(mc)?;
    hot.status = Status::Finished;
    hot.stop = Stop::Stopped {
        receipt: stop.clone(),
    };
    hot.validate_against(&binding)
        .map_err(|_| AppError::Internal)?;
    sqlx::query("UPDATE profiled_authority_hot SET state=$2 WHERE attempt_id=$1")
        .bind(attempt)
        .bind(serde_json::to_value(&hot).map_err(|_| AppError::Internal)?)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    tracing::warn!(%attempt, %node, old_boot = %proof.old_boot_id, new_boot = %proof.new_boot_id,
        release = proof.release.by, release_operation = %proof.release.operation_id,
        "stop of an attempt on a rebooted node proven by the server; its effects and source settle next");
    Ok(Outcome::Recorded {
        receipt_digest: stop.digest.as_str().to_owned(),
    })
}

/// Disposable keyset cursor for the stopped-settlement loop: each page proves
/// what it can, then [`super::stopped_settlement`] settles the proven stops.
#[derive(Default)]
pub struct Sweep {
    after: Option<Uuid>,
}
impl Sweep {
    pub async fn tick(&mut self, state: &AppState) -> Result<super::expiry::Progress, AppError> {
        let attempts = {
            let mut conn = state.store.pool.acquire().await.map_err(db)?;
            reboot::candidates(&mut conn, self.after, PAGE)
                .await
                .map_err(mc)?
        };
        if attempts.is_empty() {
            self.after = None;
            return Ok(Default::default());
        }
        let mut progress = super::expiry::Progress::default();
        for attempt in attempts {
            self.after = Some(attempt);
            progress.inspected += 1;
            match prove(state, attempt).await {
                Ok(Outcome::Recorded { .. }) => progress.closed += 1,
                Ok(Outcome::Missing(gap)) => {
                    tracing::debug!(%attempt, missing = gap.missing, "reboot stop not yet provable")
                }
                Ok(Outcome::NotApplicable) => {}
                Err(error) => {
                    tracing::warn!(%attempt, ?error, "reboot stop proof deferred");
                    progress.refused += 1;
                }
            }
        }
        Ok(progress)
    }
}
