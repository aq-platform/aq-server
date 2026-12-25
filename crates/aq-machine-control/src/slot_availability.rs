//! Read only this node's journal report, fenced by its current execution boot.
use crate::Error;
pub use aq_dashboard_contract::SlotAvailabilityState;
use aq_dashboard_contract::{SlotAvailabilityObservation, SlotAvailabilityReport};
use sqlx::PgConnection;
use uuid::Uuid;

pub const FRESH_MS: u64 = 60_000;

pub fn observation(
    node: Uuid,
    boot: Option<Uuid>,
    report: Option<SlotAvailabilityReport>,
    received: u64,
    now: u64,
) -> SlotAvailabilityObservation {
    let report = report.filter(|r| r.node_id == node && r.validate());
    let age_ms = report.as_ref().map(|_| now.saturating_sub(received));
    let state = match &report {
        None => SlotAvailabilityState::Unreported,
        Some(r) if Some(r.boot_id) != boot => SlotAvailabilityState::SupersededBoot,
        Some(_) if received > now || now - received >= FRESH_MS => SlotAvailabilityState::Stale,
        Some(_) => SlotAvailabilityState::Fresh,
    };
    SlotAvailabilityObservation {
        state,
        age_ms,
        report,
    }
}

pub async fn latest(
    conn: &mut PgConnection,
    node: Uuid,
    now: u64,
) -> Result<SlotAvailabilityObservation, Error> {
    let row: Option<(Option<String>, Option<serde_json::Value>, Option<i64>)> = sqlx::query_as(
        "SELECT COALESCE(d.boot_id::text,e.state#>>'{identity,boot_id}'),r.report->'slot_availability',r.received_at_ms FROM nodes n LEFT JOIN execution_nodes e ON e.node_id=n.id LEFT JOIN delegated_node_boots d ON d.node_id=n.id LEFT JOIN node_machine_reports r ON r.node_id=n.id WHERE n.id=$1")
        .bind(node).fetch_optional(conn).await?;
    let (boot, report, received) = row.unwrap_or_default();
    Ok(observation(
        node,
        boot.and_then(|b| b.parse().ok()),
        report.and_then(|r| serde_json::from_value(r).ok()),
        received.unwrap_or(0).max(0) as u64,
        now,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_dashboard_contract::UnavailableSlot;
    fn report(node: Uuid, boot: Uuid) -> SlotAvailabilityReport {
        SlotAvailabilityReport {
            recovery_incidents: Vec::new(),
            node_id: node,
            boot_id: boot,
            observed_at_ms: 10_000,
            unavailable: (1..=7)
                .map(|slot| UnavailableSlot {
                    slot,
                    code: "local_recovery".into(),
                    since_ms: 1_000,
                    identity: None,
                })
                .collect(),
        }
    }
    #[test]
    fn journal_holds_union_with_claims_and_leave_siblings_offerable() {
        let (node, boot) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let r = report(node, boot);
        let facts = || observation(node, Some(boot), Some(r.clone()), 10_000, 11_000);
        let view = crate::slots::assemble(12, vec![], false, facts());
        assert_eq!((view.total, view.occupied, view.idle), (12, 7, 5));
        assert!(!view.free(7));
        assert_eq!(view.first_free(), Some(8));
        assert!(view.free(12));
        let overlap = crate::slots::assemble(12, vec![1, 1, 7, 8], false, facts());
        assert_eq!((overlap.occupied, overlap.idle), (8, 4));
        for claims in [vec![], vec![1, 2]] {
            let legacy = crate::slots::assemble(12, claims, true, facts());
            assert_eq!((legacy.occupied, legacy.idle), (12, 0));
            assert!(legacy.first_free().is_none());
        }
        let detail = view.observation_detail();
        assert!(detail.contains("12 configured, 7 occupied/unavailable, 5 idle"));
        assert!(detail.contains("report age 1000ms"));
        assert!(detail.contains("slot 7 local_recovery for 9000ms"));
    }
    #[test]
    fn stale_superseded_absent_and_other_nodes_cannot_mask_slots() {
        let (node, boot) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let r = report(node, boot);
        for (facts, state) in [
            (
                observation(node, Some(boot), Some(r.clone()), 10_000, 70_000),
                SlotAvailabilityState::Stale,
            ),
            (
                observation(
                    node,
                    Some(Uuid::from_u128(3)),
                    Some(r.clone()),
                    10_000,
                    10_000,
                ),
                SlotAvailabilityState::SupersededBoot,
            ),
            (
                observation(node, Some(boot), None, 10_000, 10_000),
                SlotAvailabilityState::Unreported,
            ),
            (
                observation(Uuid::from_u128(4), Some(boot), Some(r), 10_000, 10_000),
                SlotAvailabilityState::Unreported,
            ),
        ] {
            assert_eq!(facts.state, state);
            let view = crate::slots::assemble(12, vec![8], false, facts);
            assert_eq!((view.occupied, view.idle), (1, 11));
        }
        let clear = SlotAvailabilityReport {
            unavailable: vec![],
            observed_at_ms: 11_000,
            ..report(node, boot)
        };
        let view = crate::slots::assemble(
            12,
            vec![],
            false,
            observation(node, Some(boot), Some(clear), 11_000, 11_000),
        );
        assert_eq!((view.occupied, view.idle), (0, 12));
        assert!(view.free(1));
    }
}
