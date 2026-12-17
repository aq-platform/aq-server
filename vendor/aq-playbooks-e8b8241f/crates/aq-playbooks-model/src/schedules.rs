//! Fixed-interval occurrence planning for a host-owned scheduler.
//!
//! A host MUST atomically persist the returned cursor and occurrence outbox rows
//! before delivering any occurrence. Replaying an outbox row preserves its ID.
//! This helper neither dispatches events nor owns timezone/calendar semantics.
use crate::{Hash, ModelError, digest};
use serde::{Deserialize, Serialize};

pub const MIN_BINDING_INTERVAL_MS: u64 = 30_000;
const MAX_INTERVAL_MS: u64 = i64::MAX as u64;

/// Operator-owned declaration on a binding. No schedule is part of the
/// playbook source or the compiled artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingSchedule {
    pub key: String,
    pub every_ms: u64,
}

impl BindingSchedule {
    pub fn validate_all(schedules: &[Self]) -> Result<(), ModelError> {
        use std::collections::BTreeSet;

        let mut keys = BTreeSet::new();
        if schedules.len() > 128
            || schedules.iter().any(|s| {
                !crate::valid_name(&s.key)
                    || !(MIN_BINDING_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&s.every_ms)
                    || !keys.insert(s.key.as_str())
            })
        {
            return Err(ModelError::Invalid(
                "invalid binding interval schedules".into(),
            ));
        }
        Ok(())
    }

    pub fn reference(&self) -> String {
        format!("aq.schedule/{}", self.key)
    }

    pub fn register(
        &self,
        id: String,
        scope: String,
        revision: String,
        now_ms: i64,
    ) -> Result<FixedIntervalSchedule, ModelError> {
        Self::validate_all(std::slice::from_ref(self))?;
        let start_at_ms = now_ms
            .checked_add(self.every_ms as i64)
            .ok_or_else(|| ModelError::Invalid("first schedule occurrence overflows".into()))?;
        Ok(FixedIntervalSchedule {
            id,
            scope,
            revision,
            start_at_ms,
            interval_ms: self.every_ms,
            grace_ms: 0,
            misfire: MisfirePolicy::CoalesceOnce,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MisfirePolicy {
    Skip,
    CoalesceOnce,
    BoundedCatchUp { max_occurrences: u32 },
}
impl MisfirePolicy {
    fn bounded(&self) -> bool {
        match self {
            Self::BoundedCatchUp { max_occurrences } => (1..=1024).contains(max_occurrences),
            _ => true,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixedIntervalSchedule {
    pub id: String,
    pub scope: String,
    pub revision: String,
    pub start_at_ms: i64,
    pub interval_ms: u64,
    /// An occurrence within this delay is timely under Skip. This explicit
    /// tolerance avoids requiring scheduler wakeups at an exact millisecond.
    pub grace_ms: u64,
    pub misfire: MisfirePolicy,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleCursor {
    pub schedule_fingerprint: Hash,
    pub next_index: u64,
    pub last_observed_ms: Option<i64>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleOccurrence {
    pub id: Hash,
    pub schedule_id: String,
    pub schedule_revision: String,
    pub scope: String,
    pub index: u64,
    pub scheduled_at_ms: i64,
    /// Coalescing records the complete represented range; it does not pretend
    /// that each missed occurrence was independently delivered.
    pub first_index: u64,
    pub represented_count: u64,
    pub misfired: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulePlan {
    pub cursor: ScheduleCursor,
    pub occurrences: Vec<ScheduleOccurrence>,
    pub skipped_count: u64,
    pub clock_moved_backwards: bool,
    pub due_remaining: u64,
}
impl FixedIntervalSchedule {
    pub fn validate(&self) -> Result<(), ModelError> {
        crate::validate_scope(&self.scope)?;
        let named = [&self.id, &self.scope, &self.revision]
            .iter()
            .all(|name| (1..=128).contains(&name.len()));
        let interval = (1..=MAX_INTERVAL_MS).contains(&self.interval_ms)
            && self.grace_ms < self.interval_ms
            && self.misfire.bounded();
        if !named || !interval {
            return Err(ModelError::Invalid(
                "invalid bounded fixed-interval schedule".into(),
            ));
        }
        Ok(())
    }
    pub fn cursor(&self) -> Result<ScheduleCursor, ModelError> {
        self.validate()?;
        Ok(ScheduleCursor {
            schedule_fingerprint: digest(self)?,
            next_index: 0,
            last_observed_ms: None,
        })
    }
    /// Plan bounded work without iterating through a potentially huge backlog.
    /// Catch-up retains the newest configured finite suffix, skipping older work.
    /// `batch_limit` caps emitted rows; un-emitted suffix rows remain due.
    pub fn plan(
        &self,
        cursor: &ScheduleCursor,
        now_ms: i64,
        batch_limit: usize,
    ) -> Result<SchedulePlan, ModelError> {
        self.validate()?;
        if batch_limit == 0 || batch_limit > 1024 {
            return Err(ModelError::Invalid(
                "schedule batch bound must be 1..1024".into(),
            ));
        }
        if cursor.schedule_fingerprint != digest(self)? {
            return Err(ModelError::Integrity(
                "schedule cursor revision/fingerprint".into(),
            ));
        }
        let mut plan = SchedulePlan::at(cursor, now_ms);
        if plan.clock_moved_backwards || now_ms < self.start_at_ms {
            return Ok(plan);
        }
        let elapsed = i128::from(now_ms) - i128::from(self.start_at_ms);
        let last = u64::try_from(elapsed / i128::from(self.interval_ms))
            .map_err(|_| ModelError::Invalid("schedule index overflow".into()))?;
        if last < cursor.next_index {
            return Ok(plan);
        }
        let due = last
            .checked_sub(cursor.next_index)
            .and_then(|n| n.checked_add(1))
            .ok_or_else(|| ModelError::Invalid("schedule backlog overflow".into()))?;
        let after_last = last
            .checked_add(1)
            .ok_or_else(|| ModelError::Invalid("schedule index exhausted".into()))?;
        let batch = Due {
            schedule: self,
            cursor,
            now_ms,
            last,
            due,
            after_last,
        };
        batch.fill(&mut plan, batch_limit)?;
        Ok(plan)
    }
    pub fn scheduled_at_ms(&self, index: u64) -> Result<i64, ModelError> {
        i64::try_from(
            i128::from(self.start_at_ms) + i128::from(index) * i128::from(self.interval_ms),
        )
        .map_err(|_| ModelError::Invalid("schedule timestamp overflow".into()))
    }
}

impl SchedulePlan {
    fn at(cursor: &ScheduleCursor, now_ms: i64) -> Self {
        let backwards = cursor.last_observed_ms.is_some_and(|old| now_ms < old);
        let mut next = cursor.clone();
        if !backwards {
            next.last_observed_ms = Some(now_ms);
        }
        Self {
            cursor: next,
            occurrences: vec![],
            skipped_count: 0,
            clock_moved_backwards: backwards,
            due_remaining: 0,
        }
    }
}
struct Due<'a> {
    last: u64,
    due: u64,
    after_last: u64,
    schedule: &'a FixedIntervalSchedule,
    cursor: &'a ScheduleCursor,
    now_ms: i64,
}
impl Due<'_> {
    fn fill(&self, plan: &mut SchedulePlan, batch_limit: usize) -> Result<(), ModelError> {
        let Self {
            last,
            due,
            after_last,
            ..
        } = *self;
        let cursor = self.cursor;
        let now_ms = self.now_ms;
        match self.schedule.misfire {
            MisfirePolicy::Skip => {
                let at = self.schedule.scheduled_at_ms(last)?;
                if now_ms.saturating_sub(at) as u64 <= self.schedule.grace_ms {
                    plan.occurrences.push(self.occurrence(last, last, 1)?);
                }
                plan.skipped_count = due - plan.occurrences.len() as u64;
                plan.cursor.next_index = after_last;
            }
            MisfirePolicy::CoalesceOnce => {
                plan.occurrences
                    .push(self.occurrence(last, cursor.next_index, due)?);
                plan.cursor.next_index = after_last;
            }
            MisfirePolicy::BoundedCatchUp { max_occurrences } => {
                let kept = due.min(u64::from(max_occurrences));
                plan.skipped_count = due - kept;
                let first = cursor.next_index + plan.skipped_count;
                let emitted = kept.min(batch_limit as u64);
                for index in first..first + emitted {
                    plan.occurrences.push(self.occurrence(index, index, 1)?);
                }
                plan.cursor.next_index = first + emitted;
                plan.due_remaining = kept - emitted;
            }
        }
        Ok(())
    }
    fn occurrence(
        &self,
        index: u64,
        first_index: u64,
        count: u64,
    ) -> Result<ScheduleOccurrence, ModelError> {
        let at = self.schedule.scheduled_at_ms(index)?;
        Ok(ScheduleOccurrence {
            id: digest(&(&self.cursor.schedule_fingerprint, index))?,
            schedule_id: self.schedule.id.clone(),
            schedule_revision: self.schedule.revision.clone(),
            scope: self.schedule.scope.clone(),
            index,
            scheduled_at_ms: at,
            first_index,
            represented_count: count,
            misfired: count > 1 || self.now_ms.saturating_sub(at) as u64 > self.schedule.grace_ms,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn schedule(misfire: MisfirePolicy) -> FixedIntervalSchedule {
        FixedIntervalSchedule {
            id: "heartbeat".into(),
            scope: "project".into(),
            revision: "1".into(),
            start_at_ms: 0,
            interval_ms: 100,
            grace_ms: 5,
            misfire,
        }
    }
    #[test]
    fn binding_declarations_validate_and_wait_one_interval() {
        let declaration = BindingSchedule {
            key: "test".into(),
            every_ms: MIN_BINDING_INTERVAL_MS,
        };
        assert_eq!(declaration.reference(), "aq.schedule/test");
        assert!(
            BindingSchedule::validate_all(&[declaration.clone(), declaration.clone()]).is_err()
        );
        assert!(
            BindingSchedule::validate_all(&[BindingSchedule {
                every_ms: MIN_BINDING_INTERVAL_MS - 1,
                ..declaration.clone()
            }])
            .is_err()
        );
        let registered = declaration
            .register("id".into(), "project".into(), "revision".into(), 1)
            .unwrap();
        assert_eq!(registered.start_at_ms, 30_001);
        assert!(
            registered
                .plan(&registered.cursor().unwrap(), 30_000, 1)
                .unwrap()
                .occurrences
                .is_empty()
        );
    }
    #[test]
    fn skip_records_missed_work_and_emits_only_timely_latest() {
        let s = schedule(MisfirePolicy::Skip);
        let p = s.plan(&s.cursor().unwrap(), 503, 5).unwrap();
        assert_eq!(p.skipped_count, 5);
        assert_eq!(p.occurrences[0].index, 5);
        assert!(!p.occurrences[0].misfired);
        assert_eq!(p.cursor.next_index, 6);
        let late = s.plan(&s.cursor().unwrap(), 550, 5).unwrap();
        assert!(late.occurrences.is_empty());
        assert_eq!(late.skipped_count, 6);
    }
    #[test]
    fn coalescing_replay_has_stable_identity_and_complete_range() {
        let s = schedule(MisfirePolicy::CoalesceOnce);
        let c = s.cursor().unwrap();
        let p = s.plan(&c, 550, 1).unwrap();
        assert_eq!(p, s.plan(&c, 550, 1).unwrap());
        assert_eq!(p.occurrences.len(), 1);
        assert_eq!(p.occurrences[0].first_index, 0);
        assert_eq!(p.occurrences[0].represented_count, 6);
        assert!(p.occurrences[0].misfired);
        let restored: ScheduleCursor =
            serde_json::from_str(&serde_json::to_string(&p.cursor).unwrap()).unwrap();
        assert!(s.plan(&restored, 550, 1).unwrap().occurrences.is_empty());
    }
    #[test]
    fn catchup_is_bounded_paged_and_does_not_scan_huge_backlogs() {
        let s = schedule(MisfirePolicy::BoundedCatchUp { max_occurrences: 3 });
        let p = s.plan(&s.cursor().unwrap(), 1_000_000_000, 2).unwrap();
        assert_eq!(
            p.occurrences.iter().map(|o| o.index).collect::<Vec<_>>(),
            vec![9_999_998, 9_999_999]
        );
        assert_eq!(p.skipped_count, 9_999_998);
        assert_eq!(p.due_remaining, 1);
        let next = s.plan(&p.cursor, 1_000_000_000, 2).unwrap();
        assert_eq!(next.occurrences[0].index, 10_000_000);
        assert_eq!(next.due_remaining, 0);
        assert_eq!(next.skipped_count, 0);
    }
    #[test]
    fn clock_jumps_and_changed_revisions_are_explicit() {
        let s = schedule(MisfirePolicy::CoalesceOnce);
        let p = s.plan(&s.cursor().unwrap(), 500, 1).unwrap();
        let backwards = s.plan(&p.cursor, 100, 1).unwrap();
        assert!(backwards.clock_moved_backwards);
        assert!(backwards.occurrences.is_empty());
        assert_eq!(backwards.cursor, p.cursor);
        let mut changed = s.clone();
        changed.interval_ms = 200;
        assert!(changed.plan(&p.cursor, 600, 1).is_err());
        assert!(s.plan(&p.cursor, 600, 0).is_err());
    }
}
