//! The node limits: a Settings value (`node-limits`), stored beside the other
//! Settings values and read at every use. The server sends the node's share in
//! each control reply (`aq_protocol::NodeLimits`), so a change applies at the
//! node's next admission check without a restart.
use serde::{Deserialize, Serialize};

const DAY_MS: u64 = 24 * 60 * 60 * 1000;
fn harness_fetch_timeout_ms() -> u64 {
    5 * 60 * 1000
}
fn harness_max_bundle_bytes() -> u64 {
    1024 * 1024 * 1024
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeLimits {
    /// Free sandbox storage a node needs before it requests or accepts work.
    /// Zero admits on any free space.
    pub sandbox_headroom_bytes: u64,
    /// Build-cache toolchain keys a node keeps per project; older idle ones are deleted.
    pub build_cache_keys_kept: u64,
    /// How long a node may defer sandbox admission before it needs attention.
    pub admission_deferral_attention_ms: u64,
    /// Maximum duration of one harness bundle fetch.
    #[serde(default = "harness_fetch_timeout_ms")]
    pub harness_fetch_timeout_ms: u64,
    /// Maximum archive or extracted executable size for one harness bundle.
    #[serde(default = "harness_max_bundle_bytes")]
    pub harness_max_bundle_bytes: u64,
    /// Failed recovery passes before a node archives a slot's state and frees the slot.
    /// Zero never archives for the count; the worker reads 1 as 2. Unset, the control reply
    /// omits it and each node uses its own `[retry].recovery_pass_limit`. Set it only after
    /// every node runs a worker that knows it (aq-protocol 0.1.8): older workers refuse the reply.
    #[serde(default)]
    pub recovery_pass_limit: Option<u32>,
}
impl Default for NodeLimits {
    fn default() -> Self {
        Self {
            sandbox_headroom_bytes: 32 * 1024 * 1024 * 1024,
            build_cache_keys_kept: 2,
            admission_deferral_attention_ms: 30 * 60 * 1000,
            harness_fetch_timeout_ms: harness_fetch_timeout_ms(),
            harness_max_bundle_bytes: harness_max_bundle_bytes(),
            recovery_pass_limit: None,
        }
    }
}
impl NodeLimits {
    /// Every value in its range; the message names the first that is not.
    pub fn validate(&self) -> Result<(), String> {
        let fields = [
            (
                "harness_fetch_timeout_ms",
                self.harness_fetch_timeout_ms,
                1,
                DAY_MS,
            ),
            (
                "harness_max_bundle_bytes",
                self.harness_max_bundle_bytes,
                1,
                i64::MAX as u64,
            ),
            (
                "sandbox_headroom_bytes",
                self.sandbox_headroom_bytes,
                0,
                i64::MAX as u64,
            ),
            (
                "build_cache_keys_kept",
                self.build_cache_keys_kept,
                1,
                u32::MAX as u64,
            ),
            (
                "admission_deferral_attention_ms",
                self.admission_deferral_attention_ms,
                1,
                DAY_MS,
            ),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid_and_each_range_is_checked() {
        assert_eq!(NodeLimits::default().validate(), Ok(()));
        let free = NodeLimits {
            sandbox_headroom_bytes: 0,
            ..Default::default()
        };
        assert_eq!(free.validate(), Ok(()));
        let none_kept = NodeLimits {
            build_cache_keys_kept: 0,
            ..Default::default()
        };
        assert!(
            none_kept
                .validate()
                .unwrap_err()
                .starts_with("build_cache_keys_kept is 0")
        );
        let never = NodeLimits {
            admission_deferral_attention_ms: DAY_MS + 1,
            ..Default::default()
        };
        assert!(never.validate().is_err());
        for limits in [
            NodeLimits {
                harness_fetch_timeout_ms: 0,
                ..Default::default()
            },
            NodeLimits {
                harness_max_bundle_bytes: 0,
                ..Default::default()
            },
        ] {
            assert!(limits.validate().is_err());
        }
        // Existing saved Settings gain the bundle defaults without a migration.
        let old: NodeLimits = serde_json::from_value(serde_json::json!({
            "sandbox_headroom_bytes": 0, "build_cache_keys_kept": 3,
            "admission_deferral_attention_ms": 1000,
        }))
        .unwrap();
        assert_eq!(
            old.harness_fetch_timeout_ms,
            NodeLimits::default().harness_fetch_timeout_ms
        );
        assert_eq!(
            old.harness_max_bundle_bytes,
            NodeLimits::default().harness_max_bundle_bytes
        );
        assert_eq!(old.build_cache_keys_kept, 3);
    }
}
