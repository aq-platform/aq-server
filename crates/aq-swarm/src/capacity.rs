//! Capacity assembly: per-node slots and eligibility, the slot summary and
//! provider-account availability. Pure over already-read facts.
use crate::{TimeError, exact, timestamp};
use aq_dashboard_contract::*;
use aq_selection::{
    ArtifactRef, DeliveryCapability, ExecutionTarget, NodeCeiling, ProvisioningReadiness,
};
use serde::Deserialize;
use uuid::Uuid;

/// The capability-snapshot facts capacity needs. Unknown snapshot fields are
/// ignored: the owner validated the full snapshot when the node reported it.
#[derive(Deserialize)]
pub struct Snapshot {
    #[serde(default)]
    pub target: Option<ExecutionTarget>,
    #[serde(default)]
    pub material_delivery: Option<DeliveryCapability>,
    #[serde(default)]
    pub observed_at_ms: Option<u64>,
    pub expires_at_ms: u64,
    #[serde(default)]
    pub credential_bindings: Vec<Binding>,
}
#[derive(Deserialize)]
pub struct Binding {
    #[serde(default)]
    pub credential_revision: u64,
    #[serde(default)]
    pub preparation: Option<ProvisioningReadiness>,
    pub credential_profile: ArtifactRef,
    pub available: bool,
    pub observed_at_ms: u64,
    pub expires_at_ms: u64,
}

/// `worker_status` text to health; anything but online/revoked is offline.
pub fn health(status: &str) -> WorkerHealth {
    match status {
        "online" => WorkerHealth::Online,
        "revoked" => WorkerHealth::Revoked,
        _ => WorkerHealth::Offline,
    }
}

pub fn millis(at: chrono::DateTime<chrono::Utc>) -> u64 {
    at.timestamp_millis().max(0) as u64
}

/// Unexpired snapshots of the given (unrevoked) items.
pub fn live<'a, T>(
    items: impl Iterator<Item = T>,
    snapshot: impl Fn(T) -> Option<&'a Snapshot>,
    now_ms: u64,
) -> Vec<&'a Snapshot> {
    items
        .filter_map(snapshot)
        .filter(|s| s.expires_at_ms > now_ms)
        .collect()
}

pub fn ineligible_reason(ceiling: NodeCeiling) -> IneligibleReason {
    match ceiling {
        NodeCeiling::Concurrency => IneligibleReason::NodeConcurrencyCeilingReached,
        NodeCeiling::Spend => IneligibleReason::NodeSpendCeilingReached,
        NodeCeiling::SpendUnaccounted => IneligibleReason::NodeSpendUnaccounted,
        NodeCeiling::DiskPressure => IneligibleReason::NodeDiskPressure,
    }
}

pub struct NodeInput<'a> {
    pub slot_view: Option<&'a aq_machine_control::slots::SlotView>,
    pub id: Uuid,
    pub name: &'a str,
    pub health: WorkerHealth,
    pub last_seen_ms: Option<u64>,
    pub backend_kind: Option<String>,
    pub total: Option<u32>,
    pub occupied: u32,
    pub ceiling: Option<NodeCeiling>,
    pub snapshot: Option<&'a Snapshot>,
    pub storage: Option<NodeStorage>,
    /// The machine's deferral from its fresh machine report, if it defers.
    pub sandbox_admission: Option<SandboxAdmission>,
}

pub fn node_capacity(input: NodeInput<'_>, now_ms: u64) -> Result<NodeCapacity, TimeError> {
    let NodeInput {
        slot_view,
        id,
        name,
        health,
        last_seen_ms,
        backend_kind,
        total,
        occupied,
        ceiling,
        snapshot,
        storage,
        sandbox_admission,
    } = input;
    let total = slot_view.map(|s| s.total).or(total);
    let occupied = slot_view.map_or(occupied, |s| s.occupied);
    let mut reasons = Vec::new();
    match health {
        WorkerHealth::Revoked => reasons.push(IneligibleReason::WorkerRevoked),
        WorkerHealth::Offline => reasons.push(IneligibleReason::WorkerOffline),
        WorkerHealth::Online => {}
    }
    match snapshot {
        None => reasons.push(IneligibleReason::CapabilityUnreported),
        Some(s) if s.expires_at_ms <= now_ms => reasons.push(IneligibleReason::CapabilityExpired),
        Some(_) => {}
    }
    reasons.extend(ceiling.map(ineligible_reason));
    let deferred = sandbox_admission.is_some();
    if deferred {
        reasons.push(IneligibleReason::SandboxAdmissionDeferred);
    }
    Ok(NodeCapacity {
        node: EntityRef {
            kind: "worker".into(),
            id,
            revision: None,
        },
        name: name.to_owned(),
        health,
        last_seen_at: last_seen_ms.map(timestamp).transpose()?,
        backend_kind,
        slots: NodeSlots {
            availability: slot_view.and_then(|s| s.availability.clone()),
            total,
            occupied,
            // A deferring node takes no work, so none of its slots is idle.
            idle: total.map(|t| {
                if deferred {
                    0
                } else {
                    slot_view.map_or_else(|| t.saturating_sub(occupied), |s| s.idle)
                }
            }),
        },
        eligibility: Eligibility {
            state: if reasons.is_empty() {
                EligibilityState::Eligible
            } else {
                EligibilityState::Ineligible
            },
            reasons,
        },
        capability_observed_at: snapshot
            .and_then(|s| s.observed_at_ms)
            .map(timestamp)
            .transpose()?,
        capability_fresh_until: snapshot.map(|s| timestamp(s.expires_at_ms)).transpose()?,
        storage,
        sandbox_admission,
    })
}

pub fn slot_summary(
    nodes: &[NodeCapacity],
    occupied_all: u32,
    truncated: bool,
    now_ms: u64,
) -> Result<(SlotSummary, Option<String>), TimeError> {
    let (mut total, mut idle, mut unadvertised) = (0u32, 0u32, false);
    for node in nodes.iter().filter(|n| n.health == WorkerHealth::Online) {
        match node.slots.total {
            Some(t) => {
                total = total.saturating_add(t);
                idle = idle.saturating_add(node.slots.idle.unwrap_or(0));
            }
            None => unadvertised = true,
        }
    }
    let missing_reports = nodes.iter().any(|n| {
        n.health == WorkerHealth::Online
            && n.slots
                .availability
                .as_ref()
                .is_none_or(|a| a.state != SlotAvailabilityState::Fresh)
    });
    let uncertain_idle = nodes.iter().any(|n| {
        n.health == WorkerHealth::Online
            && n.slots.idle != Some(0)
            && n.slots
                .availability
                .as_ref()
                .is_none_or(|a| a.state != SlotAvailabilityState::Fresh)
    });
    let mut gaps = Vec::new();
    if unadvertised {
        gaps.push("Some online workers advertise no slot total");
    }
    if truncated {
        gaps.push("Worker inventory exceeds the bounded read");
    }
    if missing_reports {
        gaps.push("Some online workers have no fresh current-boot slot availability report");
    }
    let observed_total = |value| {
        if unadvertised || truncated {
            Total::unknown()
        } else {
            exact(value)
        }
    };
    let reason = (!gaps.is_empty()).then(|| gaps.join("; "));
    let summary = SlotSummary {
        total: observed_total(total),
        occupied: exact(occupied_all),
        idle: if uncertain_idle {
            Total::unknown()
        } else {
            observed_total(idle)
        },
        observed_at: timestamp(now_ms)?,
        coverage: Coverage {
            state: if reason.is_some() {
                Completeness::Partial
            } else {
                Completeness::Complete
            },
            reason: reason.clone(),
        },
    };
    Ok((summary, reason))
}

pub struct AccountInput {
    pub provider: String,
    pub account_reference: String,
    pub enabled: bool,
    pub profiles: Vec<ArtifactRef>,
}

/// Per configured account: available while an unrevoked node holds an
/// unexpired installed or provisionable binding for an account credential profile.
pub fn provider_availability(
    accounts: Vec<AccountInput>,
    live: &[&Snapshot],
    now_ms: u64,
) -> Result<Vec<ProviderAvailability>, TimeError> {
    accounts
        .into_iter()
        .map(|account| {
            let (mut reported, mut available_nodes) = (Vec::new(), 0u32);
            for snapshot in live {
                let bindings: Vec<&Binding> = snapshot
                    .credential_bindings
                    .iter()
                    .filter(|b| {
                        b.observed_at_ms <= now_ms
                            && b.expires_at_ms > now_ms
                            && account.profiles.contains(&b.credential_profile)
                    })
                    .collect();
                if bindings
                    .iter()
                    .any(|b| b.available || provisionable(snapshot, b, now_ms))
                {
                    available_nodes += 1;
                }
                reported.extend(bindings);
            }
            let (state, reason) = if !account.enabled {
                (
                    AvailabilityState::Unavailable,
                    Some(AvailabilityReason::AccountDisabled),
                )
            } else if reported.is_empty() {
                (
                    AvailabilityState::Unknown,
                    Some(AvailabilityReason::NoFreshNodeReport),
                )
            } else if available_nodes > 0 {
                (AvailabilityState::Available, None)
            } else {
                (
                    AvailabilityState::Unavailable,
                    Some(AvailabilityReason::CredentialUnavailableOnNodes),
                )
            };
            Ok(ProviderAvailability {
                provider_id: account.provider,
                account_ref: account.account_reference,
                state,
                reason,
                available_nodes,
                observed_at: reported
                    .iter()
                    .map(|b| b.observed_at_ms)
                    .max()
                    .map(timestamp)
                    .transpose()?,
                fresh_until: reported
                    .iter()
                    .map(|b| {
                        b.preparation
                            .as_ref()
                            .filter(|_| !b.available)
                            .map_or(b.expires_at_ms, |p| b.expires_at_ms.min(p.expires_at_ms))
                    })
                    .max()
                    .map(timestamp)
                    .transpose()?,
            })
        })
        .collect()
}

// Inventory deliberately sets `available=false` for per-attempt delivery. Match
// the preparation, target and adapter fences used by selection before counting it.
fn provisionable(snapshot: &Snapshot, binding: &Binding, now: u64) -> bool {
    let (Some(prepared), Some(delivery), Some(target)) = (
        &binding.preparation,
        &snapshot.material_delivery,
        &snapshot.target,
    ) else {
        return false;
    };
    prepared.credential_profile == binding.credential_profile
        && prepared.credential_revision == binding.credential_revision
        && prepared.target == *target
        && matches!(target, ExecutionTarget::Worker { .. })
        && prepared.delivery.adapter == delivery.adapter
        && prepared.delivery.version == 1
        && delivery.version == 1
        && prepared.observed_at_ms <= now
        && now < prepared.expires_at_ms
}
