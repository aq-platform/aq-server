//! Graph's blocker aggregate for one task. A bounded Context cannot say that
//! every blocker is complete; this read covers all of them.
use super::{Result, Runtime, SchedulingReadError, contract, now, observed_now};
use aq_admission::TaskRevision;
use aq_human_work::BlockerSummary;

/// The longest list of unsatisfied blocker ids Graph returns.
const NAMED_LIMIT: u16 = 200;

impl Runtime {
    /// The task's blockers, aggregated by Graph regardless of Context bounds.
    pub async fn scheduling_readiness(&self, task: &TaskRevision) -> Result<BlockerSummary> {
        self.scheduling_readiness_clock(task, &now).await
    }
    /// As [`Self::scheduling_readiness`], timed by the daemon's clock.
    pub(crate) async fn scheduling_readiness_current(
        &self,
        task: &TaskRevision,
        clock: &(dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync),
    ) -> Result<BlockerSummary> {
        let observed_now = || observed_now(clock);
        self.scheduling_readiness_clock(task, &observed_now).await
    }
    async fn scheduling_readiness_clock(
        &self,
        task: &TaskRevision,
        clock: &(dyn Fn() -> Result<u64> + Sync),
    ) -> Result<BlockerSummary> {
        let (value, ..) = self
            .scheduling_get_clock(
                &format!(
                    "/v1/workspaces/{}/nodes/{}/readiness",
                    task.workspace_id, task.task_id
                ),
                &[("limit".into(), NAMED_LIMIT.to_string())],
                65_536,
                clock,
                false,
            )
            .await?;
        if !contract::upstream_valid("ReadinessSummary", &value) {
            return Err(SchedulingReadError::InvalidResponse);
        }
        BlockerSummary::parse(&value).ok_or(SchedulingReadError::InvalidResponse)
    }
}
