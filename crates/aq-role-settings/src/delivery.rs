//! The delivery limits (spec 0016 §4): a Settings value, stored beside the
//! delivery document. Every number is the owner's to set; the ranges below
//! only keep a typing mistake from storing a value no sync or transfer could
//! meaningfully use.
use serde::{Deserialize, Serialize};
use serde_json::Value;

const SECOND_MS: u64 = 1000;
const DAY_MS: u64 = 24 * 60 * 60 * SECOND_MS;
const WEEK_MS: u64 = 7 * DAY_MS;
/// The largest `max_push_bytes` Settings accepts: 64 GiB.
const MAX_PUSH_BYTES_CEILING: u64 = 64 * 1024 * 1024 * 1024;
/// The largest `check_log_bytes` Settings accepts: 1 MiB.
const CHECK_LOG_BYTES_CEILING: u64 = 1024 * 1024;

/// What the delivery path waits for, repeats and carries. Fields are in
/// milliseconds unless the name says bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryLimits {
    /// How often central aq-git syncs each bound project's default branch.
    pub main_sync_interval_ms: u64,
    /// How old the observation of `main` may be before an offer syncs it.
    pub main_freshness_ms: u64,
    /// How soon a playbook decision on the same result may be taken again.
    pub decision_repeat_ms: u64,
    /// The longest a delivery run waits for the checks of a pull request.
    pub longest_check_wait_ms: u64,
    /// The longest one git fetch or push to or from central aq-git may take.
    pub git_transfer_timeout_ms: u64,
    /// The most bytes one push to central aq-git may carry.
    pub max_push_bytes: u64,
    /// Whether a dependent task waits until each completed blocker that pushed
    /// a result has that result merged into the followed branch. A blocker
    /// that pushed nothing is satisfied at once. Settings stored before this
    /// field existed read as `true`.
    #[serde(default = "require_landed_results")]
    pub require_landed_results: bool,
    /// The most bytes of failed-job log the host keeps for a failed required
    /// check, read through the GitHub App and redacted; also the most bytes of
    /// a failed `branch.renumber_migrations` step's output kept with it.
    /// Settings stored before this field existed read as the default.
    #[serde(default = "check_log_bytes")]
    pub check_log_bytes: u64,
    /// How long a delivery hold lasts: then the task returns to an agent on
    /// its branch with current main merged in, told to test again. Also how
    /// long AQ waits before it offers a result again after a definitive
    /// publication rejection, unless the result's facts change.
    #[serde(default = "hold_followup_interval_ms")]
    pub hold_followup_interval_ms: u64,
    /// The longest a server may be away (since it last watched holds) and
    /// still continue that watch when it starts again, so a routine restart or
    /// deploy does not restart `hold_followup_interval_ms`. A longer absence
    /// (an outage) starts a new watch. Settings stored before this field
    /// existed read as the default.
    #[serde(default = "hold_watch_restart_gap_ms")]
    pub hold_watch_restart_gap_ms: u64,
    /// The longest a merge waits in the base branch's merge queue before AQ
    /// takes it out and reports it not mergeable.
    /// Settings stored before this field existed read as the default.
    #[serde(default = "longest_merge_queue_wait_ms")]
    pub longest_merge_queue_wait_ms: u64,
    /// The least time between two looks at GitHub for one running check wait
    /// or merge, so polling stays inside the GitHub App's hourly request
    /// budget. Settings stored before this field existed read as the default.
    #[serde(default = "github_poll_interval_ms")]
    pub github_poll_interval_ms: u64,
    /// How many identical `reconciliation_required` refusals of one exact
    /// result's publication AQ accepts before it stops retrying and holds the
    /// result for its project supervisor (`result.publication.redispatch`
    /// lifts the hold). Settings stored before this field existed read as the default.
    #[serde(default = "publication_refusal_limit")]
    pub publication_refusal_limit: u64,
    /// Automatic repair tasks allowed for a single delivery pull request.
    #[serde(default = "repair_attempt_limit")]
    pub repair_attempt_limit: u64,
    /// GitHub user ID whose verified commits may advance a published PR.
    /// Unset allows only merges of the protected base.
    #[serde(default)]
    pub pr_head_owner_id: Option<u64>,
}
fn require_landed_results() -> bool {
    true
}
fn check_log_bytes() -> u64 {
    16_384
}
fn hold_followup_interval_ms() -> u64 {
    DAY_MS
}
fn hold_watch_restart_gap_ms() -> u64 {
    5 * 60 * SECOND_MS
}
fn longest_merge_queue_wait_ms() -> u64 {
    4 * 60 * 60 * SECOND_MS
}
fn github_poll_interval_ms() -> u64 {
    30 * SECOND_MS
}
fn publication_refusal_limit() -> u64 {
    5
}
fn repair_attempt_limit() -> u64 {
    2
}
/// The largest `publication_refusal_limit` Settings accepts.
const PUBLICATION_REFUSAL_LIMIT_CEILING: u64 = 1000;
impl Default for DeliveryLimits {
    fn default() -> Self {
        Self {
            main_sync_interval_ms: 60_000,
            main_freshness_ms: 30_000,
            decision_repeat_ms: 120_000,
            longest_check_wait_ms: 3_600_000,
            git_transfer_timeout_ms: 600_000,
            max_push_bytes: 268_435_456,
            require_landed_results: true,
            check_log_bytes: check_log_bytes(),
            hold_followup_interval_ms: hold_followup_interval_ms(),
            hold_watch_restart_gap_ms: hold_watch_restart_gap_ms(),
            longest_merge_queue_wait_ms: longest_merge_queue_wait_ms(),
            github_poll_interval_ms: github_poll_interval_ms(),
            publication_refusal_limit: publication_refusal_limit(),
            repair_attempt_limit: repair_attempt_limit(),
            pr_head_owner_id: None,
        }
    }
}
impl DeliveryLimits {
    /// Every value in its range; the message names the first that is not.
    pub fn validate(&self) -> Result<(), String> {
        if self
            .pr_head_owner_id
            .is_some_and(|id| id == 0 || id > i64::MAX as u64)
        {
            return Err(
                "pr_head_owner_id must be a positive GitHub user ID in the signed 64-bit range"
                    .into(),
            );
        }
        let fields: [(&str, u64, u64, u64); 13] = [
            (
                "main_sync_interval_ms",
                self.main_sync_interval_ms,
                SECOND_MS,
                DAY_MS,
            ),
            (
                "main_freshness_ms",
                self.main_freshness_ms,
                SECOND_MS,
                DAY_MS,
            ),
            (
                "decision_repeat_ms",
                self.decision_repeat_ms,
                SECOND_MS,
                DAY_MS,
            ),
            (
                "longest_check_wait_ms",
                self.longest_check_wait_ms,
                SECOND_MS,
                WEEK_MS,
            ),
            (
                "git_transfer_timeout_ms",
                self.git_transfer_timeout_ms,
                SECOND_MS,
                DAY_MS,
            ),
            (
                "max_push_bytes",
                self.max_push_bytes,
                1,
                MAX_PUSH_BYTES_CEILING,
            ),
            (
                "check_log_bytes",
                self.check_log_bytes,
                1,
                CHECK_LOG_BYTES_CEILING,
            ),
            (
                "hold_followup_interval_ms",
                self.hold_followup_interval_ms,
                60 * SECOND_MS,
                WEEK_MS,
            ),
            (
                "hold_watch_restart_gap_ms",
                self.hold_watch_restart_gap_ms,
                SECOND_MS,
                DAY_MS,
            ),
            (
                "longest_merge_queue_wait_ms",
                self.longest_merge_queue_wait_ms,
                SECOND_MS,
                WEEK_MS,
            ),
            (
                "github_poll_interval_ms",
                self.github_poll_interval_ms,
                SECOND_MS,
                DAY_MS,
            ),
            (
                "publication_refusal_limit",
                self.publication_refusal_limit,
                1,
                PUBLICATION_REFUSAL_LIMIT_CEILING,
            ),
            ("repair_attempt_limit", self.repair_attempt_limit, 1, 1000),
        ];
        for (name, value, least, most) in fields {
            if !(least..=most).contains(&value) {
                return Err(format!(
                    "{name} is {value}; it must be between {least} and {most}"
                ));
            }
        }
        Ok(())
    }
}

/// Fields added after clients that send the whole limits existed: a request
/// without one keeps the stored value instead of resetting it.
const KEPT_WHEN_ABSENT: [&str; 7] = [
    "hold_followup_interval_ms",
    "longest_merge_queue_wait_ms",
    "github_poll_interval_ms",
    "publication_refusal_limit",
    "pr_head_owner_id",
    "hold_watch_restart_gap_ms",
    "repair_attempt_limit",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryLimitsChange {
    limits: DeliveryLimits,
    /// [`KEPT_WHEN_ABSENT`] by index: whether the request left it out.
    kept: [bool; KEPT_WHEN_ABSENT.len()],
}

impl DeliveryLimitsChange {
    pub(crate) fn replace(limits: DeliveryLimits) -> Self {
        Self {
            limits,
            kept: [false; KEPT_WHEN_ABSENT.len()],
        }
    }

    pub(crate) fn from_request(value: Value) -> serde_json::Result<Self> {
        let kept = KEPT_WHEN_ABSENT.map(|field| value.get(field).is_none());
        Ok(Self {
            limits: serde_json::from_value(value)?,
            kept,
        })
    }

    pub(crate) fn resolve(&self, stored: DeliveryLimits) -> DeliveryLimits {
        let mut limits = self.limits;
        if self.kept[0] {
            limits.hold_followup_interval_ms = stored.hold_followup_interval_ms;
        }
        if self.kept[1] {
            limits.longest_merge_queue_wait_ms = stored.longest_merge_queue_wait_ms;
        }
        if self.kept[2] {
            limits.github_poll_interval_ms = stored.github_poll_interval_ms;
        }
        if self.kept[3] {
            limits.publication_refusal_limit = stored.publication_refusal_limit;
        }
        if self.kept[4] {
            limits.pr_head_owner_id = stored.pr_head_owner_id;
        }
        if self.kept[5] {
            limits.hold_watch_restart_gap_ms = stored.hold_watch_restart_gap_ms;
        }
        if self.kept[6] {
            limits.repair_attempt_limit = stored.repair_attempt_limit;
        }
        limits
    }
}

impl Serialize for DeliveryLimitsChange {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Keep the earlier request shape for operation-id replay. A later
        // edit of a kept field must not alter the identity of a previous request.
        let mut value = serde_json::to_value(self.limits).map_err(serde::ser::Error::custom)?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| serde::ser::Error::custom("delivery limits must be an object"))?;
        for (field, kept) in KEPT_WHEN_ABSENT.iter().zip(self.kept) {
            if kept {
                object.remove(*field);
            }
        }
        value.serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_are_the_specified_numbers_and_valid() {
        let d = DeliveryLimits::default();
        assert_eq!(
            (
                d.main_sync_interval_ms,
                d.main_freshness_ms,
                d.decision_repeat_ms,
                d.longest_check_wait_ms,
                d.git_transfer_timeout_ms,
                d.max_push_bytes
            ),
            (60_000, 30_000, 120_000, 3_600_000, 600_000, 268_435_456)
        );
        assert!(d.require_landed_results);
        assert_eq!(d.check_log_bytes, 16_384);
        assert_eq!(d.longest_merge_queue_wait_ms, 14_400_000);
        assert_eq!(d.github_poll_interval_ms, 30_000);
        assert_eq!(d.publication_refusal_limit, 5);
        assert_eq!(d.repair_attempt_limit, 2);
        assert_eq!(d.hold_watch_restart_gap_ms, 300_000);
        assert_eq!(d.validate(), Ok(()));
    }
    #[test]
    fn each_field_is_refused_at_zero_and_over_its_maximum() {
        type Set = fn(&mut DeliveryLimits, u64);
        let setters: [(&str, Set, u64); 13] = [
            (
                "main_sync_interval_ms",
                |l, v| l.main_sync_interval_ms = v,
                DAY_MS,
            ),
            ("main_freshness_ms", |l, v| l.main_freshness_ms = v, DAY_MS),
            (
                "decision_repeat_ms",
                |l, v| l.decision_repeat_ms = v,
                DAY_MS,
            ),
            (
                "longest_check_wait_ms",
                |l, v| l.longest_check_wait_ms = v,
                WEEK_MS,
            ),
            (
                "git_transfer_timeout_ms",
                |l, v| l.git_transfer_timeout_ms = v,
                DAY_MS,
            ),
            (
                "max_push_bytes",
                |l, v| l.max_push_bytes = v,
                MAX_PUSH_BYTES_CEILING,
            ),
            (
                "check_log_bytes",
                |l, v| l.check_log_bytes = v,
                CHECK_LOG_BYTES_CEILING,
            ),
            (
                "hold_followup_interval_ms",
                |l, v| l.hold_followup_interval_ms = v,
                WEEK_MS,
            ),
            (
                "hold_watch_restart_gap_ms",
                |l, v| l.hold_watch_restart_gap_ms = v,
                DAY_MS,
            ),
            (
                "longest_merge_queue_wait_ms",
                |l, v| l.longest_merge_queue_wait_ms = v,
                WEEK_MS,
            ),
            (
                "github_poll_interval_ms",
                |l, v| l.github_poll_interval_ms = v,
                DAY_MS,
            ),
            (
                "publication_refusal_limit",
                |l, v| l.publication_refusal_limit = v,
                PUBLICATION_REFUSAL_LIMIT_CEILING,
            ),
            (
                "repair_attempt_limit",
                |l, v| l.repair_attempt_limit = v,
                1000,
            ),
        ];
        for (name, set, most) in setters {
            for bad in [0, most + 1, u64::MAX] {
                let mut limits = DeliveryLimits::default();
                set(&mut limits, bad);
                let message = limits.validate().unwrap_err();
                assert!(message.starts_with(name), "{name} at {bad}: {message}");
            }
            let mut limits = DeliveryLimits::default();
            set(&mut limits, most);
            assert_eq!(limits.validate(), Ok(()), "{name} at its maximum");
        }
    }
    #[test]
    fn limits_stored_before_landed_results_existed_require_them() {
        let mut stored = serde_json::to_value(DeliveryLimits::default()).unwrap();
        stored
            .as_object_mut()
            .unwrap()
            .remove("require_landed_results");
        let read: DeliveryLimits = serde_json::from_value(stored).unwrap();
        assert!(read.require_landed_results);
    }
    #[test]
    fn check_log_bytes_is_bounded_and_defaults_when_not_stored() {
        let mut limits = DeliveryLimits::default();
        for ok in [1, CHECK_LOG_BYTES_CEILING] {
            limits.check_log_bytes = ok;
            assert_eq!(limits.validate(), Ok(()), "{ok}");
        }
        for bad in [0, CHECK_LOG_BYTES_CEILING + 1, u64::MAX] {
            limits.check_log_bytes = bad;
            assert!(
                limits
                    .validate()
                    .unwrap_err()
                    .starts_with("check_log_bytes")
            );
        }
        let mut stored = serde_json::to_value(DeliveryLimits::default()).unwrap();
        stored.as_object_mut().unwrap().remove("check_log_bytes");
        let read: DeliveryLimits = serde_json::from_value(stored).unwrap();
        assert_eq!(read.check_log_bytes, 16_384);
    }
    #[test]
    fn the_merge_queue_wait_defaults_when_not_stored() {
        let mut stored = serde_json::to_value(DeliveryLimits::default()).unwrap();
        stored
            .as_object_mut()
            .unwrap()
            .remove("longest_merge_queue_wait_ms");
        let read: DeliveryLimits = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(read.longest_merge_queue_wait_ms, 14_400_000);
        // A client that does not know the field keeps the owner's value.
        let change = DeliveryLimitsChange::from_request(stored.clone()).unwrap();
        let owner = DeliveryLimits {
            longest_merge_queue_wait_ms: 60_000,
            ..Default::default()
        };
        assert_eq!(change.resolve(owner).longest_merge_queue_wait_ms, 60_000);
        assert_eq!(serde_json::to_value(&change).unwrap(), stored);
    }
    #[test]
    fn the_github_poll_interval_defaults_and_is_kept_when_not_sent() {
        let mut stored = serde_json::to_value(DeliveryLimits::default()).unwrap();
        stored
            .as_object_mut()
            .unwrap()
            .remove("github_poll_interval_ms");
        let read: DeliveryLimits = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(read.github_poll_interval_ms, 30_000);
        let change = DeliveryLimitsChange::from_request(stored.clone()).unwrap();
        let owner = DeliveryLimits {
            github_poll_interval_ms: 5_000,
            ..Default::default()
        };
        assert_eq!(change.resolve(owner).github_poll_interval_ms, 5_000);
        assert_eq!(serde_json::to_value(&change).unwrap(), stored);
    }
    #[test]
    fn the_publication_refusal_limit_defaults_and_is_kept_when_not_sent() {
        let mut stored = serde_json::to_value(DeliveryLimits::default()).unwrap();
        stored
            .as_object_mut()
            .unwrap()
            .remove("publication_refusal_limit");
        let read: DeliveryLimits = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(read.publication_refusal_limit, 5);
        let change = DeliveryLimitsChange::from_request(stored.clone()).unwrap();
        let owner = DeliveryLimits {
            publication_refusal_limit: 2,
            ..Default::default()
        };
        assert_eq!(change.resolve(owner).publication_refusal_limit, 2);
        assert_eq!(serde_json::to_value(&change).unwrap(), stored);
    }
    #[test]
    fn the_repair_limit_defaults_and_old_clients_keep_the_configured_limit() {
        let mut stored = serde_json::to_value(DeliveryLimits::default()).unwrap();
        stored
            .as_object_mut()
            .unwrap()
            .remove("repair_attempt_limit");
        let limits: DeliveryLimits = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(limits.repair_attempt_limit, 2);
        let change = DeliveryLimitsChange::from_request(stored.clone()).unwrap();
        let owner = DeliveryLimits {
            repair_attempt_limit: 3,
            ..limits
        };
        assert_eq!(change.resolve(owner).repair_attempt_limit, 3);
        assert_eq!(serde_json::to_value(&change).unwrap(), stored);
    }
    #[test]
    fn hold_followup_interval_has_a_minute_floor_and_defaults_for_legacy_settings() {
        let limits = DeliveryLimits {
            hold_followup_interval_ms: 59_999,
            ..Default::default()
        };
        assert!(
            limits
                .validate()
                .unwrap_err()
                .starts_with("hold_followup_interval_ms")
        );
        let mut stored = serde_json::to_value(limits).unwrap();
        stored
            .as_object_mut()
            .unwrap()
            .remove("hold_followup_interval_ms");
        let read: DeliveryLimits = serde_json::from_value(stored).unwrap();
        assert_eq!(read.hold_followup_interval_ms, DAY_MS);
        assert_eq!(read.validate(), Ok(()));
    }
    #[test]
    fn the_hold_watch_restart_gap_defaults_and_is_kept_when_not_sent() {
        let mut stored = serde_json::to_value(DeliveryLimits::default()).unwrap();
        stored
            .as_object_mut()
            .unwrap()
            .remove("hold_watch_restart_gap_ms");
        let read: DeliveryLimits = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(read.hold_watch_restart_gap_ms, 300_000);
        let change = DeliveryLimitsChange::from_request(stored.clone()).unwrap();
        let owner = DeliveryLimits {
            hold_watch_restart_gap_ms: 60_000,
            ..Default::default()
        };
        assert_eq!(change.resolve(owner).hold_watch_restart_gap_ms, 60_000);
        assert_eq!(serde_json::to_value(&change).unwrap(), stored);
    }
    #[test]
    fn unknown_and_missing_fields_are_refused() {
        let whole = serde_json::to_value(DeliveryLimits::default()).unwrap();
        let mut extra = whole.clone();
        extra["surprise"] = 1.into();
        assert!(serde_json::from_value::<DeliveryLimits>(extra).is_err());
        let mut short = whole;
        short.as_object_mut().unwrap().remove("max_push_bytes");
        assert!(serde_json::from_value::<DeliveryLimits>(short).is_err());
    }
}
