//! Swarm read model (spec 0007 phase 2), served at `GET /api/v1/swarm`.
use crate::{EntityRef, NodeSlots, ProjectRef, RanWith, Timestamp, TitledRef, WorkerHealth};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The whole swarm: the server, its machines and swarm-wide waiting reasons.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Swarm {
    /// Current slot-holding agents by provider, including offered reservations.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub provider_split: std::collections::BTreeMap<String, u32>,
    pub server: SwarmServer,
    pub machines: Vec<SwarmMachine>,
    pub waiting: SwarmWaiting,
}
/// The server root of the tree.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SwarmServer {
    pub version: String,
    pub source_revision: String,
    pub running_agents: u32,
    pub owner_availability: OwnerAvailability,
}
/// The owner's sticky availability switch (spec 0007 Q2). `unset` keeps the
/// manual observations of before; `off` stops new offers.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OwnerAvailabilityState {
    Unset,
    On,
    Off,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OwnerAvailability {
    pub state: OwnerAvailabilityState,
    /// Decimal compare-and-swap generation for swarm.availability.set.
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub generation: String,
    pub since: Option<Timestamp>,
    /// Why the state differs from the last switch, e.g. `unset` because the
    /// owner who set it is no longer an owner. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 200))]
    pub note: Option<String>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MachineKind {
    Local,
    Cloud,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MachineState {
    Online,
    Holding,
    Offline,
    Stopped,
    Booting,
}
/// A group of worker nodes that report the same machine key.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SwarmMachine {
    /// Machine key, or `node:<uuid>` for a node without one.
    pub id: String,
    pub label: String,
    pub kind: MachineKind,
    pub state: MachineState,
    pub holding: Vec<HoldReason>,
    /// Newest node heartbeat.
    pub last_seen_at: Option<Timestamp>,
    /// None when the machine is offline or has not reported.
    pub load: Option<MachineLoad>,
    pub hardware: Option<MachineHardware>,
    pub agent_max: Option<u32>,
    /// Cost of a cloud machine; always None until cost reporting exists.
    pub cost: Option<MachineCost>,
    /// Present only for a service machine (a server-held key); None for legacy and `node:` machines.
    pub control: Option<MachineControl>,
    /// Latest authenticated bundle phases; empty when no reports or requests exist.
    #[serde(default)]
    pub cli_fetch_progress: Vec<CliFetchProgress>,
    pub nodes: Vec<SwarmNode>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MachineDesired {
    Running,
    Draining,
    Stopped,
}
/// The owner's control of a service machine (spec 0007 phase 1).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MachineControl {
    pub desired: MachineDesired,
    /// Decimal compare-and-swap generation for worker.start/stop/drain.
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub generation: String,
    pub since: Option<Timestamp>,
    pub pending_handoffs: u32,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoadSource {
    Linux,
    WindowsHost,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostProbe {
    NotApplicable,
    Fresh,
    Stale,
    Missing,
}
/// Live machine load in basis points (0-10000).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MachineLoad {
    pub source: LoadSource,
    pub host_probe: HostProbe,
    pub cpu_busy_bps: u16,
    pub memory_used_bps: u16,
    /// Mean of the samples in the last 15 minutes; null when there are none.
    pub cpu_avg_15m_bps: Option<u16>,
    pub memory_avg_15m_bps: Option<u16>,
    pub samples_15m: u32,
    pub observed_at: Timestamp,
    pub fresh: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MachineHardware {
    pub logical_cpus: u32,
    pub memory_total_bytes: u64,
    pub disk_total_bytes: Option<u64>,
    pub disk_free_bytes: Option<u64>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MachineCost {
    pub currency: String,
    pub micros_per_hour: u64,
    pub started_at: Timestamp,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    Running,
    Stopped,
    Draining,
    Unreported,
}
/// The worker service state of a node.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerService {
    pub state: ServiceState,
    pub since: Option<Timestamp>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReportedState {
    Ready,
    Unavailable,
    Unreported,
}
/// Live database allocations at the instant of the swarm read. Pending manual
/// sessions count here before they occupy a scheduler slot.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SwarmAllocation {
    pub schema_version: u32,
    pub compute_claims: u64,
    pub manual_sessions: u64,
    pub observed_at: Timestamp,
}
/// Advertised sandbox templates and matching capability metadata for one boot.
/// Null boot/time/revision means unreported; unavailable string fields use
/// the literal `unreported`. An empty reported template list means none.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SandboxTemplateInventory {
    pub boot_id: Option<Uuid>,
    pub reported_at_ms: Option<u64>,
    pub inventory_revision: Option<i64>,
    pub templates_reported: bool,
    pub templates: Vec<SandboxTemplateEntry>,
}
/// One template/harness pair; a template with no reported harness still has a row.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SandboxTemplateEntry {
    pub boot_id: Uuid,
    pub reported_at_ms: Option<u64>,
    pub template_digest: String,
    pub harness: String,
    pub cli_version: String,
    pub adapter_id: String,
    pub adapter_digest: String,
}
/// One worker node of a machine.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SwarmNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability_observed_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory_rejection: Option<InventoryRejection>,
    /// Entity type `worker`.
    pub node: EntityRef,
    pub name: String,
    pub health: WorkerHealth,
    pub service: WorkerService,
    /// `docker-local`, `boat` and so on.
    pub backend_kind: Option<String>,
    pub worker_version: String,
    /// `sha256:<64 hex>` digests.
    pub sandbox_templates: Vec<String>,
    #[serde(default)]
    pub sandbox_template_inventory: SandboxTemplateInventory,
    /// Always `unreported`: no node reports it yet.
    pub agent_channel: ReportedState,
    pub last_seen_at: Option<Timestamp>,
    /// Absent when the server cannot read native allocation evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocation: Option<SwarmAllocation>,
    pub slots: NodeSlots,
    pub holding: Vec<HoldReason>,
    pub agents: Vec<SwarmAgent>,
    /// Repository seeding on the node (`POST /v1/git/seeds`): its current
    /// report, one entry per repository. Empty when the node reports none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repositories: Vec<NodeRepository>,
}
/// One repository a node holds or is seeding in the background.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeRepository {
    pub repository_id: Uuid,
    pub state: RepositoryReadiness,
    /// A blob-less (partial) clone.
    pub partial: bool,
    /// Bytes the repository holds on the node.
    pub bytes: u64,
    pub reported_at: Timestamp,
    /// When a report first showed the repository seeding in this episode.
    /// Null when unknown: first reported already ready, or reported before
    /// the server recorded episodes. A repository the node drops, or reports
    /// seeding again after ready, starts a new episode.
    pub seeding_started_at: Option<Timestamp>,
    /// When a report first showed the repository ready in this episode. Null
    /// while it is seeding, or when it was reported ready before the server
    /// recorded episodes.
    pub ready_at: Option<Timestamp>,
    /// Offer polls in this episode that routing skipped the repository on the
    /// node because the node reported it seeding: no task of its projects was
    /// admitted to the node then.
    #[serde(default)]
    pub seeding_exclusions: u64,
    /// The latest of those skips; null when there was none.
    #[serde(default)]
    pub last_seeding_exclusion_at: Option<Timestamp>,
}
/// `seeding`: not admissible on the node yet; `ready`: preferred by routing.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RepositoryReadiness {
    Seeding,
    Ready,
}
/// The latest authenticated inventory refusal observed by this server.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InventoryRejection {
    pub request_id: Uuid,
    pub observed_at_ms: u64,
    pub stage: String,
    pub status: u16,
    pub code: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IntelligenceClass {
    Fast,
    Standard,
    Deep,
}
/// Where a slot-holding attempt is.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentPhase {
    /// Offered, preparing or granted; the agent has not started.
    Starting,
    /// The agent started and its grant is live.
    Running,
    /// Stopped, cancelled or expired; the slot is not released yet.
    Finishing,
}
/// A task-holding attempt, including proven-stopped attempts awaiting settlement.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SwarmAgent {
    /// One-based durable node slot; absent only for older servers/legacy attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 1024))]
    pub slot: Option<u32>,
    pub session_id: Uuid,
    pub attempt_id: Uuid,
    pub task: Option<TitledRef>,
    pub project: ProjectRef,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub harness: Option<String>,
    /// Legacy model-based palette hint; routing_profile identifies the enforced class.
    pub intelligence_class: Option<IntelligenceClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_profile: Option<RoutingProfile>,
    pub terminal: Option<EntityRef>,
    /// When the agent started; for an attempt whose agent never started, when
    /// the attempt took the slot (`held_since`).
    pub started_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<AgentPhase>,
    /// When the attempt was offered and took its slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_since: Option<Timestamp>,
    /// Null when the attempt has no summary.
    #[serde(default)]
    pub ran_with: Option<RanWith>,
    /// Last terminal output the relay recorded. Output is not progress.
    #[serde(default)]
    pub last_output_at: Option<Timestamp>,
}
/// The authoritative intelligence profile pinned for this attempt.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoutingProfile {
    pub id: String,
    pub display_name: String,
}
/// Swarm-wide reasons why new work cannot start now.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SwarmWaiting {
    pub reasons: Vec<HoldReason>,
    /// Empty until placement produces per-agent waits.
    pub agents: Vec<WaitingAgent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub admission_capacity: Vec<AdmissionCapacity>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AdmissionCapacity {
    pub project_id: Uuid,
    pub project: AdmissionBudget,
    pub server: AdmissionBudget,
    pub recent_unattached: i64,
    /// First millisecond when all currently recent unattached charges have expired.
    /// Live attempt and offer-stage pins can still keep those artifacts charged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_unattached_expires_at_ms: Option<i64>,
    pub live_offer_stage: i64,
    pub shared_between_attempts: i64,
    pub candidate_count: i64,
    pub candidates: Vec<AdmissionCandidate>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AdmissionBudget {
    pub charged_artifacts: i64,
    pub charged_bytes: i64,
    pub artifacts_needed: i64,
    pub bytes_needed: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AdmissionCandidate {
    pub attempt_id: Uuid,
    pub task_id: Uuid,
    pub holds_task: bool,
    pub stopped: bool,
    pub authority_status: Option<String>,
    pub charged_artifacts: i64,
    /// Charge removed if this attempt ceases to be live in the observed snapshot.
    pub releasable_artifacts: i64,
    pub releasable_bytes: i64,
    pub report_id: Option<Uuid>,
    pub report_revision: Option<String>,
    pub retained_result_head: Option<String>,
    pub protected_delivery: Option<ProtectedDelivery>,
    pub owner_decision: Option<Uuid>,
    pub publication_operation: Option<Uuid>,
    pub task_hold: Option<String>,
    pub delivery_hold: Option<String>,
    pub settlement_hold: Option<String>,
    pub retention_state: Option<String>,
    pub source_transfer_pending: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProtectedDelivery {
    pub kind: String,
    pub operation_id: Uuid,
    pub reference: Option<String>,
    pub result_head: Option<String>,
    pub protected_head: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitingAgent {
    pub task: TitledRef,
    pub project: ProjectRef,
    pub provider: Option<String>,
    pub intelligence_class: Option<IntelligenceClass>,
    pub reasons: Vec<HoldReason>,
    pub since: Option<Timestamp>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HoldCode {
    WorkerOffline,
    WorkerRevoked,
    WorkerStopped,
    WorkerDraining,
    CapabilityUnreported,
    CapabilityExpired,
    MeasurementExpired,
    MeasurementUnavailable,
    NodeSpendCeilingReached,
    NodeSpendUnaccounted,
    NodeDiskPressure,
    // The machine cannot admit a sandbox now (disk headroom, daemon); it rechecks automatically.
    SandboxAdmissionDeferred,
    CpuAboveThreshold,
    MemoryAboveThreshold,
    AgentMaximumReached,
    NoMachineOnline,
    NoEligibleMachine,
    NoFreeSlot,
    // Unused: no server sends it. Spec 0008's offer and worker report rate limits were
    // removed on 2026-11-13; the code stays only because dashboard-read-1 pins it.
    HistoryRateLimited,
    // Spec 0008: a live sealed-history cap holds new work.
    HistoryCapReached,
    // R6: a project has tasks a server-side hold keeps from being offered.
    TasksHeld,
    // A granted attempt's agent did not start within its launch deadline (`waiting.reasons`).
    LaunchOverdue,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HoldReason {
    pub code: HoldCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remedy: Option<String>,
}

/// Coarse fetch status. Workers currently report installed/waiting, not byte counters.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CliFetchState {
    Pending,
    Installed,
    Failed,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CliFetchProgress {
    pub cli: String,
    pub version: String,
    pub state: CliFetchState,
    pub bundle_digest: Option<String>,
    /// requested, awaiting_report, installed, or waiting; never inferred download percent.
    pub phase: String,
    /// Server request start; null for an unsolicited worker report.
    pub started_at: Option<Timestamp>,
    pub updated_at: Timestamp,
    pub last_error: Option<String>,
    /// Whether the worker report is within the inventory freshness interval.
    pub fresh: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn swarm_enums_serialize_snake_case() {
        assert_eq!(
            serde_json::to_value(MachineState::Holding).unwrap(),
            "holding"
        );
        assert_eq!(
            serde_json::to_value(LoadSource::WindowsHost).unwrap(),
            "windows_host"
        );
        assert_eq!(
            serde_json::to_value(HostProbe::NotApplicable).unwrap(),
            "not_applicable"
        );
        assert_eq!(
            serde_json::to_value(ServiceState::Unreported).unwrap(),
            "unreported"
        );
        assert_eq!(
            serde_json::to_value(HoldCode::NoFreeSlot).unwrap(),
            "no_free_slot"
        );
        assert_eq!(
            serde_json::to_value(HoldCode::HistoryRateLimited).unwrap(),
            "history_rate_limited"
        );
        assert_eq!(
            serde_json::to_value(HoldCode::HistoryCapReached).unwrap(),
            "history_cap_reached"
        );
        assert_eq!(
            serde_json::to_value(HoldCode::TasksHeld).unwrap(),
            "tasks_held"
        );
        assert_eq!(
            serde_json::to_value(IntelligenceClass::Deep).unwrap(),
            "deep"
        );
    }
    #[test]
    fn hold_reason_omits_absent_remedy_and_refuses_unknown_fields() {
        let r = HoldReason {
            code: HoldCode::WorkerOffline,
            message: "Worker is offline".into(),
            remedy: None,
        };
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            serde_json::json!({"code":"worker_offline","message":"Worker is offline"})
        );
        assert!(
            serde_json::from_value::<HoldReason>(
                serde_json::json!({"code":"worker_offline","message":"m","extra":1})
            )
            .is_err()
        );
    }
    #[test]
    fn schema_lists_the_swarm_response() {
        assert!(crate::schema().to_string().contains("SwarmMachine"));
    }
}
