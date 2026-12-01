//! Graph's blocker aggregate is independent of bounded Context neighborhoods.
use aq_admission::{Invalid, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockerReadiness {
    pub ready: bool,
    pub total_blockers: u64,
    pub satisfied_blockers: u64,
    pub unsatisfied_blocker_ids: Vec<Uuid>,
    pub unsatisfied_blockers_truncated: bool,
}
impl BlockerReadiness {
    pub fn validate(&self) -> Result<()> {
        let missing = self
            .total_blockers
            .checked_sub(self.satisfied_blockers)
            .ok_or(Invalid("invalid Graph readiness"))?;
        let ids: std::collections::BTreeSet<_> = self.unsatisfied_blocker_ids.iter().collect();
        let listed = ids.len() as u64;
        if (self.ready && missing != 0)
            || listed != self.unsatisfied_blocker_ids.len() as u64
            || ids.iter().any(|id| id.is_nil())
            || listed > 200
            || listed > missing
            || (missing > 0 && listed == 0)
            || self.unsatisfied_blockers_truncated != (listed < missing)
        {
            return Err(Invalid("invalid Graph readiness"));
        }
        Ok(())
    }
}
