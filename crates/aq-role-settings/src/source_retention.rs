//! The source-retention byte limits: a Settings value (`source-retention-limits`),
//! stored beside the other Settings values and read at every use, so a change
//! applies to the next reservation without a restart. The paths, the sockets
//! and the other source-retention settings stay in the server file.
use serde::{Deserialize, Serialize};

/// Allowed [`SourceRetentionLimits::max_staging_bytes`].
pub const STAGING_BYTES: std::ops::RangeInclusive<u64> = 1..=i64::MAX as u64;
/// Allowed [`SourceRetentionLimits::max_bundle_bytes`].
pub const BUNDLE_BYTES: std::ops::RangeInclusive<u64> = 1..=1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRetentionLimits {
    /// All staged source bytes the server holds at once, across every node.
    pub max_staging_bytes: u64,
    /// The largest bundle or artifact one export or upload may carry.
    pub max_bundle_bytes: u64,
}
impl Default for SourceRetentionLimits {
    fn default() -> Self {
        Self {
            max_staging_bytes: 64 * 1024 * 1024 * 1024,
            max_bundle_bytes: 1024 * 1024 * 1024,
        }
    }
}
impl SourceRetentionLimits {
    /// Every value in its range; the message names the first that is not.
    pub fn validate(&self) -> Result<(), String> {
        let fields = [
            ("max_staging_bytes", self.max_staging_bytes, &STAGING_BYTES),
            ("max_bundle_bytes", self.max_bundle_bytes, &BUNDLE_BYTES),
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
}
