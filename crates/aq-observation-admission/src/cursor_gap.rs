use super::*;

/// The worker's durable cursor and retained range, paired with a fresh server
/// transport status for the same store. This evidence cannot advance a cursor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CursorGap {
    pub node_id: Uuid,
    pub owner_id: Uuid,
    pub store_id: Uuid,
    pub admitted_boot_id: Uuid,
    pub server_owner_revision: u64,
    pub worker_owner_revision: u64,
    pub server_through: u64,
    pub worker_acknowledged_through: u64,
    /// Inclusive. Omit or use null when the worker has no pending records.
    pub retained: Option<RetainedRange>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RetainedRange {
    pub first: u64,
    pub last: u64,
}

impl Validate for CursorGap {
    fn validate(&self) -> Result<(), ContractError> {
        for id in [
            self.node_id,
            self.owner_id,
            self.store_id,
            self.admitted_boot_id,
        ] {
            valid_id(id)?;
        }
        ensure(
            (2..=i64::MAX as u64).contains(&self.server_owner_revision)
                && self.worker_owner_revision >= 2
                && self
                    .server_owner_revision
                    .saturating_sub(self.worker_owner_revision)
                    <= 1
                && self.worker_owner_revision <= self.server_owner_revision,
            "cursor gap owner revisions",
        )?;
        ensure(
            self.server_through < i64::MAX as u64
                && self.worker_acknowledged_through < i64::MAX as u64,
            "cursor gap sequence bounds",
        )?;
        if let Some(range) = &self.retained {
            ensure(
                range.first == self.worker_acknowledged_through + 1
                    && range.last >= range.first
                    && range.last < i64::MAX as u64
                    && range.last - self.worker_acknowledged_through <= MAX_PENDING_DISTANCE,
                "cursor gap retained range",
            )?;
        }
        Ok(())
    }
}
