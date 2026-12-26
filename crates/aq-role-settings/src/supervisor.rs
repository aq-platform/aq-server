//! The `supervisor` Settings group (long-running supervisors, design §7 and
//! P1): every limit of the supervisor controller, digest, mail and bridge. A
//! Settings value stored beside the delivery limits; an owner edit takes effect
//! on the next read, without a deploy. Turning off host execution also
//! cancels in-flight host commands.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

const SECOND_MS: u64 = 1000;
const HOUR_MS: u64 = 60 * 60 * SECOND_MS;
const DAY_MS: u64 = 24 * HOUR_MS;
const WEEK_MS: u64 = 7 * DAY_MS;
const GIB: u64 = 1024 * 1024 * 1024;

macro_rules! limits {
    ($($(#[$doc:meta])* $name:ident: $default:expr, $least:expr, $most:expr;)*) => {
        /// What the supervisors wait for, repeat and carry. Fields are in
        /// milliseconds unless the name says otherwise. Fields a stored value
        /// lacks read as their default, which is off for every permission.
        ///
        /// Reading a stored value ignores fields this build does not know: a
        /// newer server may add fields while older controllers still read the
        /// shared value (version skew). Owner writes stay strict
        /// ([`SupervisorLimitsChange::from_request`] refuses unknown fields),
        /// and a known field with a value of the wrong type still fails.
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(default)]
        pub struct SupervisorLimits {
            $($(#[$doc])* pub $name: u64,)*
            /// Owner-installed GitHub credential profile; absent means disabled.
            pub github_profile: Option<String>,
            /// Permit project supervisors as well as the global supervisor.
            pub github_projects_enabled: bool,
            /// Home project for automatically filed AQ product repairs.
            pub repair_project: Option<uuid::Uuid>,
            /// AQ sibling projects that each repair needs to be able to write.
            pub repair_workspace_projects: Vec<uuid::Uuid>,
        }
        impl Default for SupervisorLimits {
            fn default() -> Self {
                Self { $($name: $default,)* github_profile: None, github_projects_enabled: false,
                    repair_project: None, repair_workspace_projects: Vec::new() }
            }
        }
        impl SupervisorLimits {
            /// Every value in its range; the message names the first that is not.
            pub fn validate(&self) -> Result<(), String> {
                if let Some(name) = &self.github_profile
                    && (name.is_empty() || name.len() > 64 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))) {
                    return Err("github_profile must be a profile name (letters, digits, underscore or dash; 1–64 bytes)".into());
                }
                let siblings: std::collections::BTreeSet<_> = self.repair_workspace_projects.iter().collect();
                if self.repair_project.is_some_and(|id| id.is_nil())
                    || siblings.len() != self.repair_workspace_projects.len()
                    || siblings.len() > 16
                    || siblings.iter().any(|id| id.is_nil() || Some(**id) == self.repair_project) {
                    return Err("repair projects must be distinct project IDs".into());
                }
                let fields: &[(&str, u64, u64, u64)] =
                    &[$((stringify!($name), self.$name, $least, $most),)*];
                for &(name, value, least, most) in fields {
                    if !(least..=most).contains(&value) {
                        return Err(format!(
                            "{name} is {value}; it must be between {least} and {most}"
                        ));
                    }
                }
                Ok(())
            }
        }
    };
}

limits! {
    /// How often the digest is typed into a supervisor session; 0 is off.
    digest_interval_ms: 600_000, 0, WEEK_MS;
    /// Minimum interval between event inputs; 0 delivers events without batching.
    event_wake_interval_ms: 600_000, 0, WEEK_MS;
    /// How long a project may show no progress before the digest says so.
    digest_no_progress_ms: 1_800_000, SECOND_MS, WEEK_MS;
    /// How long a dependency may keep active work waiting while slots are idle.
    digest_dependency_wait_ms: 1_800_000, SECOND_MS, WEEK_MS;
    /// How many repeated failures of one kind the digest reports.
    digest_repeat_failures: 5, 1, 1000;
    /// Distinct failures with one signature before AQ files one repair and
    /// stops repeating the operation; 0 is off.
    repair_failure_count: 2, 0, 1000;
    /// The lookback for grouping recovery failures.
    repair_failure_window_ms: 1_800_000, SECOND_MS, WEEK_MS;
    /// A continuous recovery hold or task hold escalates after this long.
    repair_no_progress_ms: 1_800_000, SECOND_MS, WEEK_MS;
    /// Maximum number of new repair tasks prepared per supervisor tick.
    repair_tasks_per_tick: 8, 1, 1000;
    /// Number of recovery observations included in a repair task view.
    repair_evidence_rows: 12, 1, 12;
    /// How long an operation may run before the digest reports it.
    digest_operation_running_ms: 900_000, SECOND_MS, WEEK_MS;
    /// The window over which the digest compares throughput.
    digest_throughput_window_ms: 21_600_000, SECOND_MS, WEEK_MS;
    /// The throughput drop, in percent, the digest reports.
    digest_throughput_drop_pct: 50, 1, 100;
    /// How long a finding may stay open before the digest calls it stale.
    digest_stale_finding_ms: 3_600_000, SECOND_MS, WEEK_MS;
    /// How many repeated overrides of one thing the digest reports.
    digest_repeat_overrides: 3, 1, 1000;
    /// The most inputs AQ types into one session per hour; 0 is off.
    inputs_per_hour: 30, 0, 100_000;
    /// How many idle points pass before an undelivered input is typed again.
    redeliver_after_idle_count: 2, 1, 1000;
    /// How many restarts in a row make a crash loop; 0 is off.
    crashloop_restarts: 3, 0, 1000;
    /// The context size, in tokens, at which a session is renewed at an idle
    /// point; 0 is off.
    context_renew_tokens: 150_000, 0, 10_000_000;
    /// How long a supervisor's bridge credential lives.
    credential_ttl_ms: HOUR_MS, SECOND_MS, WEEK_MS;
    /// How old a heartbeat may be before the session counts as stale.
    heartbeat_stale_ms: 120_000, SECOND_MS, DAY_MS;
    /// The most serialized bytes of task facts added to one supervisor wake.
    wake_task_context_max_bytes: 1536, 256, 2048;
    /// The most bytes of the supervisor document installed in each turn; 0 is
    /// no limit.
    document_max_bytes: 16_384, 0, u64::MAX;
    /// The most bytes of a supervisor's notes.
    notes_max_bytes: 65_536, 1, 16 * 1024 * 1024;
    /// The most actions one inspect read returns.
    inspect_actions: 50, 1, 10_000;
    /// The most terminal lines one supervisor.inspect read returns.
    inspect_terminal_lines: 100, 1, 10_000;
    /// The most bytes of the terminal snapshot, after redaction.
    inspect_terminal_max_bytes: 16_384, 1, 1_048_576;
    /// The most log lines one platform.diagnostics read returns.
    diagnostics_log_lines: 200, 1, 10_000;
    /// The most characters of a platform.diagnostics query.
    diagnostics_query_chars: 200, 1, 10_000;
    /// The most mail messages kept per supervisor.
    mail_retained_messages: 5000, 1, 1_000_000;
    /// 1 lets `server.restart` run. Off (0) by default: the owner opts in.
    server_restart_enabled: 0, 0, 1;
    /// 1 lets `server.deploy` run. Off (0) by default: the owner opts in.
    server_deploy_enabled: 0, 0, 1;
    /// 1 lets the global supervisor run `host.exec`. Turning it off cancels active calls.
    host_exec_enabled: 0, 0, 1;
<<<<<<< HEAD
    /// 1 lets a sealed playbook run `server.deploy` (host catalog 2.15.0);
    /// `server_deploy_enabled` must be on too. Off (0) by default.
    playbook_server_deploy_enabled: 0, 0, 1;
    /// 1 lets a sealed playbook run `worker.rollout.start`;
    /// `server_deploy_enabled` must be on too. Off (0) by default.
    playbook_worker_rollout_enabled: 0, 0, 1;
    /// 1 lets a sealed playbook run `worker.slot.release`, which archives a
    /// held slot's state and frees the slot. Off (0) by default.
    playbook_slot_release_enabled: 0, 0, 1;
    /// 1 lets a sealed playbook run `worker.slot.recover` from a
    /// reconciliation archive. Off (0) by default.
    playbook_slot_recover_enabled: 0, 0, 1;
    /// 1 lets a sealed playbook run `owner.escalate`. Off (0) by default.
    playbook_owner_escalate_enabled: 0, 0, 1;
=======
    /// 1 lets the global supervisor approve a read-only source request between projects
    /// itself (`workspace.binding.reapprove` with no owner decision), so it is not asked of
    /// the owner. Off (0) by default: the owner opts in.
    read_grants_enabled: 0, 0, 1;
>>>>>>> refs/remotes/central/main
    /// The least time from one `server.restart` or `server.deploy` request to
    /// the next, whatever the first one's outcome; 0 is no cool-down.
    server_control_cooldown_ms: 300_000, 0, DAY_MS;
    /// How long a restarted or deployed server has to answer its health check
    /// before the host rolls a deploy back.
    server_control_health_timeout_ms: 120_000, 5 * SECOND_MS, HOUR_MS;
    /// How long the host has for a whole operation (a deploy builds first)
    /// before the operation ends as `host_timeout`.
    server_control_timeout_ms: 1_800_000, 60 * SECOND_MS, DAY_MS;
    /// How long a running program (the server, a worker) may be behind its
    /// main branch before the health check lists it; 0 is off.
    health_build_behind_ms: DAY_MS, 0, 4 * WEEK_MS;
    /// How long a worker may hold a slot before the health check lists it; 0 is off.
    health_slot_held_ms: HOUR_MS, 0, WEEK_MS;
    /// How long the health check lists a run that lost unpushed work or ended
    /// with no result report; 0 is off.
    health_lost_work_ms: DAY_MS, 0, 4 * WEEK_MS;
    /// Free disk bytes below which the health check lists a host and AQ orders
    /// a reclaim; 0 is off. Keep it well above the node limit
    /// `sandbox_headroom_bytes`, below which no agent starts.
    health_disk_free_bytes: 64 * GIB, 0, i64::MAX as u64;
    /// Home disk free bytes below which health lists the host; 0 is off.
    health_home_disk_free_bytes: 64 * GIB, 0, i64::MAX as u64;
    /// Release-script pre-deploy dumps retained by periodic reclaim. The newest
    /// dump and dumps referenced by current/previous deploys always survive.
    reclaim_predeploy_dumps_kept: 5, 1, 1000;
    /// The least time from one disk reclaim order to the next; 0 orders none.
    /// Off (0) by default: AQ deletes nothing on the host until it is switched on.
    reclaim_interval_ms: 0, 0, WEEK_MS;
    /// Pre-deploy database dumps a reclaim keeps in each dump folder, newest
    /// first; 0 deletes none.
    reclaim_dumps_kept: 3, 0, 1000;
    /// How long a build folder must be idle, and how old an image must be,
    /// before a reclaim deletes it; 0 deletes neither.
    reclaim_old_ms: DAY_MS, 0, 4 * WEEK_MS;
    /// A worker rollout rolls its build back when an updated node reports
    /// more held slots than this, and more than before its update; 0 is off.
    worker_rollout_held_slots: 1, 0, 1024;
    /// Idle slots that one node still on the previous build keeps for repair
    /// tasks while a worker rollout is open; 0 keeps none.
    worker_rollout_repair_slots: 1, 0, 1024;
}

impl SupervisorLimits {
    /// Check the document that is installed in each supervisor turn.
    pub fn validate_document(&self, markdown: &str) -> Result<(), String> {
        let limit = self.document_max_bytes;
        if limit != 0 && markdown.len() as u64 > limit {
            return Err(format!(
                "The supervisor document is {} bytes, over the limit of {} bytes",
                markdown.len(),
                self.document_max_bytes
            ));
        }
        Ok(())
    }
}

/// A request for the group: the fields it states. A field it leaves out keeps
/// the stored value, so a client that does not know a field cannot reset it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorLimitsChange {
    stated: Map<String, Value>,
}

impl SupervisorLimitsChange {
    pub(crate) fn replace(limits: SupervisorLimits) -> Self {
        match serde_json::to_value(limits) {
            Ok(Value::Object(stated)) => Self { stated },
            _ => unreachable!("the settings serialize as an object"),
        }
    }

    /// Refuses a request that is not an object, names an unknown field or
    /// gives a field a value of the wrong type.
    pub(crate) fn from_request(value: Value) -> serde_json::Result<Self> {
        let Value::Object(stated) = value else {
            return Err(serde::de::Error::custom("the limits must be an object"));
        };
        let known = Self::replace(SupervisorLimits::default()).stated;
        if let Some(unknown) = stated.keys().find(|field| !known.contains_key(*field)) {
            return Err(serde::de::Error::custom(format!(
                "unknown field `{unknown}`"
            )));
        }
        serde_json::from_value::<SupervisorLimits>(Value::Object(stated.clone()))?;
        Ok(Self { stated })
    }

    pub(crate) fn resolve(&self, stored: SupervisorLimits) -> serde_json::Result<SupervisorLimits> {
        let mut merged = serde_json::to_value(stored)?;
        if let Value::Object(fields) = &mut merged {
            fields.extend(self.stated.clone());
        }
        serde_json::from_value(merged)
    }
}

impl Serialize for SupervisorLimitsChange {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.stated.serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_bytes_follow_the_setting_and_old_values_keep_the_default() {
        let old: SupervisorLimits = serde_json::from_str(OLD_FORMAT).unwrap();
        assert_eq!(old.document_max_bytes, 16_384);
        assert!(old.validate_document(&"a".repeat(16_384)).is_ok());
        assert!(old.validate_document(&"a".repeat(16_385)).is_err());
        let custom = SupervisorLimits {
            document_max_bytes: 4,
            ..old
        };
        assert!(custom.validate_document("éé").is_ok());
        assert!(
            custom
                .validate_document("ééa")
                .unwrap_err()
                .contains("limit of 4 bytes")
        );
        let off = SupervisorLimits {
            document_max_bytes: 0,
            ..custom.clone()
        };
        assert_eq!(off.validate(), Ok(()));
        assert!(off.validate_document(&"a".repeat(1_000_000)).is_ok());
        let change = SupervisorLimitsChange::from_request(serde_json::json!({
            "document_max_bytes": 32_768, "wake_task_context_max_bytes": 1024
        }))
        .unwrap();
        let resolved = change.resolve(custom).unwrap();
        assert_eq!(resolved.document_max_bytes, 32_768);
        assert_eq!(resolved.wake_task_context_max_bytes, 1024);
        assert!(resolved.validate().is_ok());
    }

    #[test]
    fn github_profile_is_opt_in_validated_and_preserved_by_partial_updates() {
        let defaults = SupervisorLimits::default();
        assert_eq!(defaults.github_profile, None);
        assert!(!defaults.github_projects_enabled);
        let configured: SupervisorLimits =
            serde_json::from_value(serde_json::json!({"github_profile":"owner-github"})).unwrap();
        assert!(configured.validate().is_ok());
        let change =
            SupervisorLimitsChange::from_request(serde_json::json!({"inspect_actions":7})).unwrap();
        assert_eq!(
            change
                .resolve(configured)
                .unwrap()
                .github_profile
                .as_deref(),
            Some("owner-github")
        );
        for name in ["", "../profile", "contains space"] {
            let bad = SupervisorLimits {
                github_profile: Some(name.into()),
                ..Default::default()
            };
            assert!(bad.validate().is_err());
        }
        assert!(
            SupervisorLimitsChange::from_request(serde_json::json!({"github_projects_enabled":1}))
                .is_err()
        );
    }
    #[test]
    fn the_defaults_are_the_specified_numbers_and_valid() {
        let d = SupervisorLimits::default();
        assert_eq!(
            [
                d.digest_interval_ms,
                d.event_wake_interval_ms,
                d.digest_no_progress_ms,
                d.digest_repeat_failures,
                d.digest_operation_running_ms,
                d.digest_throughput_window_ms,
                d.digest_throughput_drop_pct,
                d.digest_stale_finding_ms,
                d.digest_repeat_overrides,
                d.inputs_per_hour,
                d.redeliver_after_idle_count,
                d.crashloop_restarts,
                d.context_renew_tokens,
                d.credential_ttl_ms,
                d.heartbeat_stale_ms,
                d.notes_max_bytes,
                d.inspect_actions,
                d.inspect_terminal_lines,
                d.inspect_terminal_max_bytes,
                d.diagnostics_log_lines,
                d.diagnostics_query_chars,
                d.mail_retained_messages,
                d.server_restart_enabled,
                d.server_deploy_enabled,
                d.host_exec_enabled,
                d.playbook_server_deploy_enabled,
                d.playbook_worker_rollout_enabled,
                d.playbook_slot_release_enabled,
                d.playbook_slot_recover_enabled,
                d.playbook_owner_escalate_enabled,
                d.server_control_cooldown_ms,
                d.server_control_health_timeout_ms,
                d.server_control_timeout_ms,
            ],
            [
                600_000, 600_000, 1_800_000, 5, 900_000, 21_600_000, 50, 3_600_000, 3, 30, 2, 3,
                150_000, 3_600_000, 120_000, 65_536, 50, 100, 16_384, 200, 200, 5000, 0, 0, 0, 0,
                0, 0, 0, 0, 300_000, 120_000, 1_800_000
            ]
        );
        assert_eq!(d.document_max_bytes, 16_384);
        assert_eq!(d.wake_task_context_max_bytes, 1536);
        assert_eq!(d.validate(), Ok(()));
    }

    #[test]
    fn the_off_limits_accept_zero_and_the_others_do_not() {
        let off = [
            "digest_interval_ms",
            "event_wake_interval_ms",
            "inputs_per_hour",
            "crashloop_restarts",
            "context_renew_tokens",
            "document_max_bytes",
            "server_restart_enabled",
            "server_deploy_enabled",
            "host_exec_enabled",
<<<<<<< HEAD
            "playbook_server_deploy_enabled",
            "playbook_worker_rollout_enabled",
            "playbook_slot_release_enabled",
            "playbook_slot_recover_enabled",
            "playbook_owner_escalate_enabled",
=======
            "read_grants_enabled",
>>>>>>> refs/remotes/central/main
            "server_control_cooldown_ms",
            "health_build_behind_ms",
            "health_slot_held_ms",
            "health_lost_work_ms",
            "health_disk_free_bytes",
            "health_home_disk_free_bytes",
            "reclaim_interval_ms",
            "reclaim_dumps_kept",
            "reclaim_old_ms",
            "repair_failure_count",
            "worker_rollout_held_slots",
            "worker_rollout_repair_slots",
        ];
        let whole = serde_json::to_value(SupervisorLimits::default()).unwrap();
        for field in whole
            .as_object()
            .unwrap()
            .keys()
<<<<<<< HEAD
            // The numeric limits; github_* and repair_project(s) are not numbers.
=======
>>>>>>> refs/remotes/central/main
            .filter(|f| whole[f.as_str()].is_u64())
        {
            let mut zero = whole.clone();
            zero[field] = 0.into();
            let limits: SupervisorLimits = serde_json::from_value(zero).unwrap();
            match limits.validate() {
                Ok(()) => assert!(off.contains(&field.as_str()), "{field} accepts 0"),
                Err(message) => {
                    assert!(!off.contains(&field.as_str()), "{field} is off at 0");
                    assert!(message.starts_with(field.as_str()), "{message}");
                }
            }
            // The supervisor document has no largest limit.
            if field == "document_max_bytes" {
                continue;
            }
            let mut huge = whole.clone();
            huge[field] = u64::MAX.into();
            let limits: SupervisorLimits = serde_json::from_value(huge).unwrap();
            let message = limits.validate().unwrap_err();
            assert!(message.starts_with(field.as_str()), "{message}");
        }
        let limits = SupervisorLimits {
            digest_throughput_drop_pct: 101,
            ..Default::default()
        };
        assert!(limits.validate().is_err());
    }

    #[test]
    fn absent_fields_read_as_defaults_and_unknown_owner_fields_are_refused() {
        let read: SupervisorLimits = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(read, SupervisorLimits::default());
        let some: SupervisorLimits =
            serde_json::from_value(serde_json::json!({"inputs_per_hour": 7})).unwrap();
        assert_eq!(some.inputs_per_hour, 7);
        assert_eq!(some.digest_interval_ms, 600_000);
        let mut extra = serde_json::to_value(SupervisorLimits::default()).unwrap();
        extra["surprise"] = 1.into();
        let error = SupervisorLimitsChange::from_request(extra).unwrap_err();
        assert!(error.to_string().contains("surprise"), "{error}");
        assert!(
            SupervisorLimitsChange::from_request(serde_json::json!({"inputs_per_hour": 7, "x": 1}))
                .is_err()
        );
        assert!(SupervisorLimitsChange::from_request(Value::Null).is_err());
        assert!(SupervisorLimitsChange::from_request(serde_json::json!([1])).is_err());
    }

    /// A stored value written before `github_*` and `server_deploy_enabled`
    /// existed (non-sensitive fixture).
    const OLD_FORMAT: &str = include_str!("../fixtures/supervisor-limits-old.json");
    /// A stored value written by a newer server that added fields this build
    /// does not know (non-sensitive fixture).
    const ADDITIVE: &str = include_str!("../fixtures/supervisor-limits-additive.json");

    #[test]
    fn an_old_format_stored_value_reads_with_permissions_off() {
        let read: SupervisorLimits = serde_json::from_str(OLD_FORMAT).unwrap();
        assert_eq!(read.inputs_per_hour, 12);
        assert_eq!(read.heartbeat_stale_ms, 90_000);
        assert_eq!(
            (
                read.server_restart_enabled,
                read.server_deploy_enabled,
                read.github_profile.as_deref(),
                read.github_projects_enabled
            ),
            (0, 0, None, false)
        );
        assert_eq!(read.validate(), Ok(()));
    }

    #[test]
    fn a_stored_value_with_additive_fields_reads_its_known_fields() {
        let stored: Value = serde_json::from_str(ADDITIVE).unwrap();
        assert!(stored.get("future_supervisor_toggle").is_some());
        let read: SupervisorLimits = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(read.inputs_per_hour, 9);
        assert_eq!(read.server_deploy_enabled, 1);
        assert_eq!(read.github_profile.as_deref(), Some("owner-github"));
        assert_eq!(read.validate(), Ok(()));
        // The same value is not an acceptable owner write.
        assert!(SupervisorLimitsChange::from_request(stored).is_err());
    }

    #[test]
    fn a_malformed_known_field_still_fails_to_read() {
        let mut stored: Value = serde_json::from_str(ADDITIVE).unwrap();
        stored["inputs_per_hour"] = "many".into();
        assert!(serde_json::from_value::<SupervisorLimits>(stored).is_err());
        let mut stored: Value = serde_json::from_str(ADDITIVE).unwrap();
        stored["github_projects_enabled"] = 1.into();
        assert!(serde_json::from_value::<SupervisorLimits>(stored).is_err());
        assert!(serde_json::from_value::<SupervisorLimits>(Value::Null).is_err());
    }

    #[test]
    fn a_request_keeps_the_stored_value_of_a_field_it_leaves_out() {
        let change =
            SupervisorLimitsChange::from_request(serde_json::json!({"inputs_per_hour": 7}))
                .unwrap();
        let stored = SupervisorLimits {
            digest_interval_ms: 60_000,
            ..Default::default()
        };
        let resolved = change.resolve(stored.clone()).unwrap();
        assert_eq!(
            (resolved.inputs_per_hour, resolved.digest_interval_ms),
            (7, 60_000)
        );
        assert_eq!(
            serde_json::to_value(&change).unwrap(),
            serde_json::json!({"inputs_per_hour": 7})
        );
        let whole = SupervisorLimitsChange::replace(SupervisorLimits::default());
        assert_eq!(whole.resolve(stored).unwrap(), SupervisorLimits::default());
    }
}
