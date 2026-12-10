//! Bounded evidence returned by the enrolled receipt recovery receiver.
use super::*;
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Report {
    pub(super) ok: bool,
    phase: String,
    pub(super) details: Details,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Details {
    status: String,
    refusal: Option<String>,
    replayed: Replayed,
    release: Release,
    handoff: Handoff,
    inventory_contract: String,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Replayed {
    stopped: bool,
    result: bool,
    outbox_kinds: Vec<String>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Release {
    state: String,
    at_ms: Option<u64>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Handoff {
    state: String,
    report_id: Option<Uuid>,
}

impl Report {
    pub(super) fn verify(&self) -> Result<()> {
        let d = &self.details;
        let success = matches!(d.status.as_str(), "recovered" | "already_complete");
        let refusal_valid = d.refusal.as_deref().is_none_or(|code| {
            matches!(
                code,
                "unknown_attempt"
                    | "generation_mismatch"
                    | "boot_mismatch"
                    | "slot_reassigned"
                    | "node_scope_mismatch"
                    | "digest_mismatch"
                    | "ambiguous_match"
                    | "outbox_entry_unknown"
            )
        });
        let kinds = &d.replayed.outbox_kinds;
        let stopped = kinds.iter().any(|v| v == "stopped");
        let result = kinds.iter().any(|v| v == "result");
        let replay_matches = kinds.len() == usize::from(stopped) + usize::from(result)
            && stopped == d.replayed.stopped
            && result == d.replayed.result
            && kinds.iter().all(|v| v == "stopped" || v == "result");
        let status_valid = success
            || matches!(
                d.status.as_str(),
                "handoff_pending"
                    | "release_held"
                    | "started_unverified"
                    | "inventory_refused"
                    | "conflict"
                    | "slot_occupied"
                    | "stale_node"
                    | "stale_boot"
                    | "stale_attempt"
                    | "wrong_generation"
                    | "invalid_scope"
                    | "unsupported"
                    | "unavailable"
                    | "transport_error"
            );
        if self.phase != PHASE
            || d.inventory_contract != "receipt-inventory-v2"
            || !status_valid
            || !refusal_valid
            || !replay_matches
            || self.ok != success
            || !matches!(d.release.state.as_str(), "held" | "released" | "none")
            || !matches!(d.handoff.state.as_str(), "pending" | "delivered" | "none")
            || (d.handoff.state == "delivered" && d.handoff.report_id.is_none_or(|v| v.is_nil()))
            || (success
                && (d.refusal.is_some()
                    || d.release.state != "released"
                    || d.handoff.state != "delivered"
                    || ((d.status == "already_complete") != kinds.is_empty())))
        {
            return Err(bad("Inconsistent receipt recovery evidence"));
        }
        Ok(())
    }
    pub(super) fn delivered_report(&self) -> Option<Uuid> {
        (self.details.handoff.state == "delivered")
            .then_some(self.details.handoff.report_id)
            .flatten()
    }
}
