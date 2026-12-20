//! The source-retention limits: a Settings value (`source-retention-limits`),
//! stored beside the other Settings values and read at every use, so a change
//! applies to the next reservation or GC sweep without a restart. The paths,
//! the sockets and the other source-retention settings stay in the server file.
use serde::{Deserialize, Serialize};

/// Allowed [`SourceRetentionLimits::max_staging_bytes`].
pub const STAGING_BYTES: std::ops::RangeInclusive<u64> = 1..=i64::MAX as u64;
/// Allowed [`SourceRetentionLimits::max_bundle_bytes`].
pub const BUNDLE_BYTES: std::ops::RangeInclusive<u64> = 1..=1024 * 1024 * 1024;
/// Allowed [`SourceRetentionLimits::gc_socket_deadline_ms`]: the range the
/// server file allows its aq-git `git_deadline_ms`.
pub const GC_SOCKET_DEADLINE_MS: std::ops::RangeInclusive<u64> = 1_000..=300_000;

fn gc_socket_deadline_ms() -> u64 {
    5_000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRetentionLimits {
    /// All staged source bytes the server holds at once, across every node.
    pub max_staging_bytes: u64,
    /// The largest bundle or artifact one export or upload may carry.
    pub max_bundle_bytes: u64,
    /// The source retention GC's aq-git socket deadline, in milliseconds: the
    /// budget it gives aq-git for one `retention.inspect`, and how long past
    /// any request's budget it waits for aq-git's own reply before it defers
    /// the candidate to a later sweep. Settings stored before this field
    /// existed read as the default (5 s).
    #[serde(default = "gc_socket_deadline_ms")]
    pub gc_socket_deadline_ms: u64,
}
impl Default for SourceRetentionLimits {
    fn default() -> Self {
        Self {
            max_staging_bytes: 64 * 1024 * 1024 * 1024,
            max_bundle_bytes: 1024 * 1024 * 1024,
            gc_socket_deadline_ms: gc_socket_deadline_ms(),
        }
    }
}
impl SourceRetentionLimits {
    /// Every value in its range; the message names the first that is not.
    pub fn validate(&self) -> Result<(), String> {
        let fields = [
            ("max_staging_bytes", self.max_staging_bytes, &STAGING_BYTES),
            ("max_bundle_bytes", self.max_bundle_bytes, &BUNDLE_BYTES),
            (
                "gc_socket_deadline_ms",
                self.gc_socket_deadline_ms,
                &GC_SOCKET_DEADLINE_MS,
            ),
        ];
        for (name, value, range) in fields {
            if !range.contains(&value) {
                let (least, most) = (range.start(), range.end());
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
        let defaults = SourceRetentionLimits::default();
        assert_eq!(defaults.max_staging_bytes, 68_719_476_736);
        assert_eq!(defaults.max_bundle_bytes, 1_073_741_824);
        assert_eq!(defaults.validate(), Ok(()));
        let big = SourceRetentionLimits {
            max_staging_bytes: 128 * 1024 * 1024 * 1024,
            ..Default::default()
        };
        assert_eq!(big.validate(), Ok(()));
        let none = SourceRetentionLimits {
            max_staging_bytes: 0,
            ..Default::default()
        };
        assert!(
            none.validate()
                .unwrap_err()
                .starts_with("max_staging_bytes is")
        );
        let huge = SourceRetentionLimits {
            max_bundle_bytes: 1024 * 1024 * 1024 + 1,
            ..Default::default()
        };
        assert!(
            huge.validate()
                .unwrap_err()
                .starts_with("max_bundle_bytes is")
        );
    }

    #[test]
    fn gc_socket_deadline_defaults_to_five_seconds_and_is_bounded() {
        assert_eq!(
            SourceRetentionLimits::default().gc_socket_deadline_ms,
            5_000
        );
        // A value stored before the field existed reads as the default.
        let stored: SourceRetentionLimits =
            serde_json::from_str(r#"{"max_staging_bytes":1,"max_bundle_bytes":1}"#).unwrap();
        assert_eq!(stored.gc_socket_deadline_ms, 5_000);
        for (value, valid) in [
            (999, false),
            (1_000, true),
            (300_000, true),
            (300_001, false),
        ] {
            let limits = SourceRetentionLimits {
                gc_socket_deadline_ms: value,
                ..Default::default()
            };
            match limits.validate() {
                Ok(()) => assert!(valid, "{value} accepted"),
                Err(message) => {
                    assert!(!valid, "{value} refused");
                    assert!(message.starts_with("gc_socket_deadline_ms is"), "{message}");
                }
            }
        }
    }
}
