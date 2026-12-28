//! The refusals before a request is written. The caller reads the numbers from
//! Settings and the facts from the operations table, in one transaction that
//! then records the operation, so two requests cannot both pass.
use crate::protocol::{ErrorCode, Kind};
use uuid::Uuid;

/// The owner's Settings for the two commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub restart_enabled: bool,
    pub deploy_enabled: bool,
    /// The least time between one operation's request and the next.
    pub cooldown_ms: u64,
}

/// What the operations table says now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Facts {
    /// A restart or deploy that has no outcome yet.
    pub open: Option<Uuid>,
    /// When the newest operation, whatever its outcome, was requested.
    pub last_requested_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: ErrorCode,
    pub message: String,
    /// For a cool-down: when to try again.
    pub retry_after_ms: Option<u64>,
}
impl Refusal {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retry_after_ms: None,
        }
    }
}

/// Settings first, then an operation in progress, then the cool-down.
pub fn admit(kind: Kind, limits: Limits, facts: Facts, now_ms: i64) -> Result<(), Refusal> {
    let enabled = match kind {
        Kind::Restart => limits.restart_enabled,
        Kind::Deploy | Kind::WorkerUpdate => limits.deploy_enabled,
    };
    if !enabled {
        return Err(Refusal::new(
            ErrorCode::Disabled,
            format!(
                "server.{} is off; the owner turns it on in Settings",
                kind.as_str()
            ),
        ));
    }
    if let Some(open) = facts.open {
        return Err(Refusal::new(
            ErrorCode::InProgress,
            format!("operation {open} has not finished"),
        ));
    }
    if let Some(last) = facts.last_requested_at_ms {
        let ready_at = last.saturating_add(i64::try_from(limits.cooldown_ms).unwrap_or(i64::MAX));
        if now_ms < ready_at {
            let wait = (ready_at - now_ms) as u64;
            return Err(Refusal {
                retry_after_ms: Some(wait),
                ..Refusal::new(
                    ErrorCode::CoolingDown,
                    format!("the last operation was too recent; try again in {wait} ms"),
                )
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ON: Limits = Limits {
        restart_enabled: true,
        deploy_enabled: true,
        cooldown_ms: 1000,
    };

    #[test]
    fn each_command_needs_its_own_setting() {
        let restart_only = Limits {
            deploy_enabled: false,
            ..ON
        };
        assert_eq!(
            admit(Kind::Restart, restart_only, Facts::default(), 0),
            Ok(())
        );
        let refused = admit(Kind::Deploy, restart_only, Facts::default(), 0).unwrap_err();
        assert_eq!(refused.code, ErrorCode::Disabled);
        let off = Limits {
            restart_enabled: false,
            ..ON
        };
        assert_eq!(
            admit(Kind::Restart, off, Facts::default(), 0)
                .unwrap_err()
                .code,
            ErrorCode::Disabled
        );
    }

    #[test]
    fn an_open_operation_refuses_both_kinds_before_the_cool_down() {
        let facts = Facts {
            open: Some(Uuid::from_u128(7)),
            last_requested_at_ms: Some(0),
        };
        for kind in [Kind::Restart, Kind::Deploy] {
            let refused = admit(kind, ON, facts, 10).unwrap_err();
            assert_eq!(refused.code, ErrorCode::InProgress);
            assert!(refused.message.contains(&Uuid::from_u128(7).to_string()));
        }
    }

    #[test]
    fn the_cool_down_counts_from_the_last_request_and_says_how_long_to_wait() {
        let facts = Facts {
            open: None,
            last_requested_at_ms: Some(10_000),
        };
        let refused = admit(Kind::Restart, ON, facts, 10_400).unwrap_err();
        assert_eq!(refused.code, ErrorCode::CoolingDown);
        assert_eq!(refused.retry_after_ms, Some(600));
        assert_eq!(admit(Kind::Restart, ON, facts, 11_000), Ok(()));
        let none = Limits {
            cooldown_ms: 0,
            ..ON
        };
        assert_eq!(admit(Kind::Restart, none, facts, 10_000), Ok(()));
    }
}
