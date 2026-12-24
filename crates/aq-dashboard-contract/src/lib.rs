//! dashboard-read-1 projections. These read claims never grant execution/control.
pub mod action_contract;
pub mod attention;
pub mod capabilities;
pub mod feedback_contract;
pub mod overview;
pub mod result_metadata;
pub mod review_view;
pub mod slot_availability;
pub mod supervisor_activity;
pub mod supervisor_inbox;
pub mod swarm_contract;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
pub use slot_availability::*;
pub use swarm_contract::*;
use uuid::Uuid;
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(transparent)]
pub struct Revision(#[schemars(regex(pattern = "^[1-9][0-9]{0,39}$"))] pub String);
/// Reference pins retain the owner's numeric revision or exact content digest.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ReferenceRevision {
    Revision(Revision),
    Digest(Digest),
}
impl From<Revision> for ReferenceRevision {
    fn from(value: Revision) -> Self {
        Self::Revision(value)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct Timestamp(
    #[schemars(regex(
        pattern = "^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\\.[0-9]{3}Z$"
    ))]
    pub String,
);
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct Digest(#[schemars(regex(pattern = "^sha256:[0-9a-f]{64}$"))] pub String);
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Scope {
    AllAuthorized,
    Project { project_id: Uuid },
}
impl Scope {
    pub fn project(&self) -> Option<Uuid> {
        match self {
            Self::AllAuthorized => None,
            Self::Project { project_id } => Some(*project_id),
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub enum ApiVersion {
    #[serde(rename = "dashboard-read-1")]
    Read1,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Completeness {
    Complete,
    Partial,
    Unknown,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Coverage {
    pub state: Completeness,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Reported,
    Unknown,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub observed_at: Timestamp,
    pub fresh_until: Timestamp,
    pub source: String,
    pub quality: Quality,
    pub coverage: Completeness,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Envelope<T, V = ApiVersion> {
    pub api_version: V,
    pub request_id: Uuid,
    pub server_time: Timestamp,
    pub scope: Scope,
    pub data: T,
    pub observation: Observation,
    pub pending_operations: Vec<Uuid>,
    pub coverage: Coverage,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub enum CapabilityVersion {
    #[serde(rename = "1")]
    V1,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Capability {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_retention: Option<OperationRetention>,
    pub name: String,
    pub version: CapabilityVersion,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Principal {
    pub id: Uuid,
    pub display_name: String,
    pub authorization_revision: Revision,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Product {
    pub version: String,
    pub dashboard_digest: Option<Digest>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractRef {
    pub name: String,
    pub version: ContractVersion,
    pub digest: Digest,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub enum ContractVersion {
    #[serde(rename = "dashboard-read-1")]
    Read1,
    #[serde(rename = "dashboard-actions-1")]
    Actions1,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub page_size: u16,
    pub max_page_size: u16,
    pub snapshot_members: u16,
    pub snapshot_ttl_ms: u32,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Supervisor {
    pub status: String,
    pub conversation_id: Option<Uuid>,
    pub reason: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Bootstrap {
    pub principal: Principal,
    pub product: Product,
    pub contracts: Vec<ContractRef>,
    pub capabilities: Vec<Capability>,
    pub limits: Limits,
    pub default_scope: Scope,
    pub global_supervisor: Supervisor,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Accuracy {
    Exact,
    Estimated,
    Unknown,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Total {
    pub value: Option<u32>,
    pub accuracy: Accuracy,
}
impl Total {
    pub fn unknown() -> Self {
        Self {
            value: None,
            accuracy: Accuracy::Unknown,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub snapshot_id: Uuid,
    pub total: Total,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectRef {
    pub id: Uuid,
    pub label: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EntityRef {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<ReferenceRevision>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TitledRef {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<ReferenceRevision>,
    pub title: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionIdentity {
    Remote {
        node_id: Uuid,
        boot_id: Uuid,
        attempt_id: Uuid,
        session_id: Uuid,
        assignment_generation: Revision,
    },
    Central {
        authority_id: Uuid,
        session_id: Uuid,
        generation: Revision,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub harness: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProcessObservation {
    /// One of `unknown`, `awaiting`, `working`, `quiet`, `stale`, `degraded`, `ended`
    /// (`aq_stall_ladder::freshness::State`), decided from the attempt's
    /// observation ledger with the stall ladder's own windows.
    pub state: String,
    /// When the server decided the state, and until when to trust it.
    pub observed_at: Timestamp,
    pub fresh_until: Timestamp,
    /// Why, for the states that need saying: `no_observation_source`
    /// (unknown), `no_observation_within_grace` (stale),
    /// `telemetry_ingress_refused` (degraded) or `no_progress_within_evidence_window` (quiet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When the server last recorded an observation event of the attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_observation_at: Option<Timestamp>,
    /// When it last recorded one that counts as progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_progress_at: Option<Timestamp>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitRef {
    pub id: Uuid,
    pub explanation: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Controller {
    pub state: String,
    pub label: Option<String>,
}
/// Historical authenticated worker receipts, independent of process freshness.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionLifecycle {
    pub started_at: Option<Timestamp>,
    pub stopped_at: Option<Timestamp>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionSummary {
    pub id: Uuid,
    pub label: String,
    pub task: Option<TitledRef>,
    pub attempt_id: Option<Uuid>,
    pub project: ProjectRef,
    pub profile: Profile,
    pub authority: String,
    pub observation: ProcessObservation,
    pub wait: Option<WaitRef>,
    pub controller: Controller,
    pub terminal: Option<EntityRef>,
    pub session_identity: SessionIdentity,
    pub record_revision: Option<Revision>,
    pub execution_authority: String,
    pub source_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<SessionLifecycle>,
    /// Last terminal output the relay recorded for this session. Output is
    /// not progress: repaints and heartbeats also advance it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_at: Option<Timestamp>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileRevision {
    pub name: String,
    pub revision: Revision,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionDetail {
    #[serde(flatten)]
    pub summary: SessionSummary,
    pub profile_revisions: Vec<ProfileRevision>,
    pub permissions: Vec<String>,
    pub last_activity_at: Option<Timestamp>,
    /// Independently pinned from the authorized retained offer, never usage input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_binding: Option<aq_lifecycle_api::Binding>,
    /// Absent when the attempt has no summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran_with: Option<RanWith>,
}
/// What an attempt ran with (spec 0014 §7.1), as every read shows it: the
/// serialized form of `aq_role_settings::attempts::RanWith`.
/// `snapshot_digest` is null for an attempt recorded before roles and
/// profiles.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RanWith {
    pub role: String,
    pub level: String,
    pub provider: String,
    pub model: String,
    pub reasoning: String,
    pub harness: String,
    pub execution_profile: String,
    pub snapshot_digest: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Counts {
    pub running: Total,
    pub ready: Total,
    pub needs_you: Total,
    pub recovering: Total,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Constraint {
    pub kind: String,
    pub explanation: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InMotion {
    pub project: ProjectRef,
    pub running: Total,
    pub next_constraint: Option<Constraint>,
    pub last_progress_at: Option<Timestamp>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Overview {
    pub counts: Counts,
    pub attention: Vec<AttentionItem>,
    pub in_motion: Vec<InMotion>,
    pub recent_outcomes: Vec<RecentOutcome>,
    #[serde(default)]
    pub sources: Vec<SourceObservation>,
}
/// Kinds an attention entry can have. Since 2026-12-09 the list carries the
/// decisions the owner answers (`decision`, `question`) and
/// `sandbox_admission_deferred`, whose threshold is an owner Setting.
/// `blocked`, `failed`, `uncertain_operation`, `worker_offline` and
/// `internal_work` stay valid values for older clients and filters, but no
/// entry has them: those records stay on their own reads.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AttentionKind {
    Decision,
    Question,
    Blocked,
    Failed,
    UncertainOperation,
    WorkerOffline,
    // A worker has deferred sandbox admission longer than the node-limits Setting allows.
    SandboxAdmissionDeferred,
    // Failed internal work a supervisor could not fix (spec 0012 §8); the
    // subject is the affected item, not the internal run. A plain comment
    // keeps the schema a flat enum.
    InternalWork,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActionDescriptor {
    pub kind: String,
    pub label: String,
    pub subject: EntityRef,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttentionItem {
    pub id: String,
    pub kind: AttentionKind,
    pub title: String,
    pub project: Option<ProjectRef>,
    pub reason: String,
    pub impact: String,
    pub since: Option<Timestamp>,
    pub subject: EntityRef,
    pub action: Option<ActionDescriptor>,
    /// True when the entry is informational and may be cleared with
    /// `POST /api/v1/attention/{attention_id}/dismiss`. Clearing hides this notification
    /// for the caller only; it never resolves the underlying record. Absent
    /// (false) for unresolved decisions and other entries that need their own
    /// controls.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dismissible: bool,
    /// The open owner question behind a `question` entry. Absent for other kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<AttentionQuestion>,
}
/// An open owner question as the attention list shows it. The entry's
/// `project` is the question's project and `subject` its decision; answering
/// it (`question.answer`) removes the entry.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AttentionQuestion {
    /// The task the question is about. Absent for a question about no task,
    /// such as one a supervisor asks about a worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<Uuid>,
    /// The question, as asked.
    pub text: String,
    /// The answer choices, in order: a choice question's options, else the
    /// choices of a supervisor's escalation of this revision. Empty for a
    /// free-text question nobody offered choices for.
    pub choices: Vec<String>,
    /// The choice the escalating supervisor recommends, when there is one.
    pub recommended_choice: Option<String>,
}
impl AttentionKind {
    /// Whether entries of this kind belong in the list. Failures, blocked work,
    /// offline workers and uncertain operations are nothing the owner answers:
    /// they stay on their own reads (internal work, Work, workers, operations).
    pub fn listed(&self) -> bool {
        !matches!(
            self,
            Self::Blocked
                | Self::Failed
                | Self::UncertainOperation
                | Self::WorkerOffline
                | Self::InternalWork
        )
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecentOutcome {
    pub subject: TitledRef,
    pub project: ProjectRef,
    pub outcome: String,
    pub at: Timestamp,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceObservation {
    pub source: String,
    pub project: Option<ProjectRef>,
    pub observation: Option<Observation>,
    pub coverage: Coverage,
    pub total: Total,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QuotaState {
    Known,
    Unknown,
    Unavailable,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuotaWindow {
    pub id: String,
    pub label: String,
    pub starts_at: Option<Timestamp>,
    pub resets_at: Option<Timestamp>,
    #[schemars(range(min = 0.0, max = 100.0))]
    pub used_percent: Option<f64>,
    pub used: Option<f64>,
    pub limit: Option<f64>,
    pub unit: String,
    pub state: QuotaState,
    pub observation: Observation,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderScope {
    ProviderAccount,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResetCreditState {
    Known,
    Unknown,
    Unavailable,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResetGrant {
    pub label: String,
    pub remaining_count: Option<u32>,
    pub expires_at: Option<Timestamp>,
    pub usable_now: Option<bool>,
    pub clears: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResetCredits {
    pub state: ResetCreditState,
    pub available_count: Option<u32>,
    pub grants: Option<Vec<ResetGrant>>,
    pub observation: Observation,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderUsage {
    pub provider_id: String,
    pub account_ref: String,
    pub account_label: String,
    pub scope: ProviderScope,
    pub windows: Vec<QuotaWindow>,
    pub preferred_window_id: Option<String>,
    pub availability_ref: Option<EntityRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub antigravity_quota_pools: Vec<AntigravityQuotaPool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_credits: Option<ResetCredits>,
    /// Prepaid credit balance, independent of banked resets and of the
    /// included windows. Read only; never purchased or reloaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepaid_credits: Option<PrepaidCredits>,
    /// The owner's credit preference for this account, when one is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_preference: Option<CreditPreferenceStatus>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AntigravityQuotaPool {
    pub id: String,
    pub label: String,
    pub weekly: AntigravityQuotaWindow,
    pub five_hour: AntigravityQuotaWindow,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AntigravityQuotaWindow {
    #[schemars(range(min = 0.0, max = 100.0))]
    pub remaining_percent: Option<f64>,
    pub resets_at: Option<Timestamp>,
    pub observation: Option<Observation>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrepaidCredits {
    /// `known` only with an explicit `has_credits` and `unlimited` report.
    pub state: ResetCreditState,
    pub has_credits: Option<bool>,
    pub unlimited: Option<bool>,
    /// Decimal balance exactly as reported, when stated.
    pub balance: Option<String>,
    pub observation: Observation,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CreditPreferenceReason {
    /// Fresh positive balance: the account stays preferred past its included limit.
    Active,
    PolicyExpired,
    BalanceMissing,
    BalanceStale,
    BalanceExhausted,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreditPreferenceStatus {
    pub ends_at: Timestamp,
    /// Why selection does or does not prefer the account now.
    pub selection_reason: CreditPreferenceReason,
}
/// X1/X2 installation capacity: slot load, per-node placement eligibility and
/// per-account provider availability. Owner-only and installation-wide.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Capacity {
    pub slots: SlotSummary,
    pub nodes: Vec<NodeCapacity>,
    pub providers: Vec<ProviderAvailability>,
}
/// Shared compute slots across online, unrevoked nodes. Occupied includes native
/// attempts without stop proof and claimed manual sessions. Historical servers
/// can leave totals unknown; current counts come from server Settings.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SlotSummary {
    pub total: Total,
    pub occupied: Total,
    pub idle: Total,
    pub observed_at: Timestamp,
    pub coverage: Coverage,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkerHealth {
    Online,
    Offline,
    Revoked,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EligibilityState {
    Eligible,
    Ineligible,
}
/// Why placement would refuse new work on a node. Ceiling reasons are the
/// placement refusal codes.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IneligibleReason {
    WorkerOffline,
    WorkerRevoked,
    CapabilityUnreported,
    CapabilityExpired,
    NodeConcurrencyCeilingReached,
    NodeSpendCeilingReached,
    NodeSpendUnaccounted,
    NodeDiskPressure,
    /// The node's machine cannot admit a sandbox now (`NodeCapacity.sandbox_admission`).
    SandboxAdmissionDeferred,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Eligibility {
    pub state: EligibilityState,
    pub reasons: Vec<IneligibleReason>,
}
/// A node's slots: `total`/`idle` are null when no backend advertises them.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeSlots {
    /// Worker source coverage and reasons; absent in older server responses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<SlotAvailabilityObservation>,
    pub total: Option<u32>,
    pub occupied: u32,
    pub idle: Option<u32>,
}
/// The latest SBX25 storage report for a node.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeStorage {
    pub used_bps: u16,
    pub disk_total_bytes: u64,
    pub disk_used_bytes: u64,
    pub disk_free_bytes: u64,
    pub disk_reserved_bytes: u64,
    pub preserved_count: u64,
    pub preserved_bytes: u64,
    pub observed_at: Timestamp,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeCapacity {
    pub node: EntityRef,
    pub name: String,
    pub health: WorkerHealth,
    pub last_seen_at: Option<Timestamp>,
    pub backend_kind: Option<String>,
    pub slots: NodeSlots,
    pub eligibility: Eligibility,
    pub capability_observed_at: Option<Timestamp>,
    pub capability_fresh_until: Option<Timestamp>,
    pub storage: Option<NodeStorage>,
    /// Present while the node's machine defers sandbox admission; its slots are not idle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_admission: Option<SandboxAdmission>,
}
/// Why a machine cannot admit a sandbox now (it rechecks automatically): the worker's code
/// (`sandbox_disk_headroom_unavailable`, ...), since when, and for a disk shortfall the bytes
/// available and required.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SandboxAdmission {
    pub code: String,
    pub since: Timestamp,
    pub available_bytes: Option<u64>,
    pub required_bytes: Option<u64>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AvailabilityState {
    Available,
    Unavailable,
    Unknown,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AvailabilityReason {
    AccountDisabled,
    NoFreshNodeReport,
    CredentialUnavailableOnNodes,
}
/// One configured provider account's availability from unexpired node
/// credential reports. `observed_at` is the newest report used; it is null
/// when no unexpired node reports the account's credential profiles.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderAvailability {
    pub provider_id: String,
    pub account_ref: String,
    pub state: AvailabilityState,
    pub reason: Option<AvailabilityReason>,
    pub available_nodes: u32,
    pub observed_at: Option<Timestamp>,
    pub fresh_until: Option<Timestamp>,
}
/// Owner-specific identity: playbook names are not UUIDs.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
pub enum SearchType {
    Task,
    Session,
    Result,
    Playbook,
    Knowledge,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchRef {
    pub kind: SearchType,
    pub id: String,
    pub revision: ReferenceRevision,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchHit {
    pub r#ref: SearchRef,
    pub title: String,
    pub excerpt: String,
    pub project: ProjectRef,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchGroup {
    pub r#type: SearchType,
    pub hits: Vec<SearchHit>,
    pub has_more: bool,
    pub next_cursor: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Search {
    pub groups: Vec<SearchGroup>,
    pub sources: Vec<SourceObservation>,
    pub snapshot_id: Uuid,
}
/// H3 rung-5 quarantine: scoped to one session and its task lineage, never the worker.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StallQuarantine {
    pub scope: String,
    pub lineage_id: Uuid,
    pub reason: String,
    pub escalation: String,
    pub at: Timestamp,
}
/// H3 stall-ladder episode for one attempt, with the evidence it last judged.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StallState {
    pub rung: String,
    /// Episode compare-and-set revision; zero for a freshly opened episode.
    pub revision: u64,
    pub rung_since: Timestamp,
    pub updated_at: Timestamp,
    /// Evidence the ladder has explained away (for example an open tool or a wait).
    pub explanation: Option<String>,
    /// Evidence the ladder has observed up to.
    pub observed_through: Option<Timestamp>,
    pub nudges: u32,
    pub deferrals: u32,
    pub notified: bool,
    pub incidents: u32,
    pub quarantine: Option<StallQuarantine>,
}
/// Latest semantic progress (turn, tool, question or assistant text), never terminal output.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProgressObservation {
    pub observed_at: Timestamp,
}
/// H4 wait for this attempt; `observed_at` is the newest member check.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitObservation {
    pub id: Uuid,
    pub phase: String,
    pub revision: u64,
    pub observed_at: Option<Timestamp>,
    pub next_due: Option<Timestamp>,
    pub deadline: Option<Timestamp>,
    pub hold_reason: Option<String>,
}
/// H3 nudge (ladder or owner) and its F3 mailbox delivery.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NudgeObservation {
    pub message_id: Uuid,
    /// `stall_ladder` or `owner`.
    pub source: String,
    pub created_at: Timestamp,
    pub inbox_only: bool,
    /// `delivered`, `unknown`, `inbox_only` or `queued`.
    pub delivery: String,
    pub delivered_at: Option<Timestamp>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RateCardRef {
    pub provider: String,
    pub model: String,
    pub revision: u64,
}
/// H2 task-lineage ledger totals; spend is a known lower bound unless complete.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LineageUsage {
    pub lineage_id: Uuid,
    pub ledger_revision: u64,
    pub spent_microunits: Option<u64>,
    pub currency: Option<String>,
    pub complete: bool,
    /// Current configured rate-card revision for this session's provider and model.
    pub rate_card: Option<RateCardRef>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactSource {
    pub id: String,
    pub version: String,
    pub digest: Digest,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContextSource {
    pub artifact: ArtifactSource,
    pub provenance: String,
    pub delivery: String,
    pub required: bool,
}
/// Where the launch instructions came from; credentials are never projected.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InstructionProvenance {
    pub catalog: ArtifactSource,
    pub agent_profile: ArtifactSource,
    pub modules: Vec<ArtifactSource>,
    pub context: Vec<ContextSource>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PermissionScope {
    pub operation: String,
    pub resource: String,
}
/// H7 terminal replay key: `GET /api/v1/terminals/{terminal_id}/output` serves the
/// snapshot and replay for exactly this terminal identity and epoch.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TerminalReplayRef {
    pub terminal_id: Uuid,
    pub epoch: u64,
    pub last_output_at: Option<Timestamp>,
}
/// Owner-only operations facts for one session (G10 Agents views).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionOperations {
    pub session_id: Uuid,
    pub attempt_id: Uuid,
    pub stall: Option<StallState>,
    pub semantic_progress: Option<ProgressObservation>,
    pub wait: Option<WaitObservation>,
    pub nudges: Vec<NudgeObservation>,
    /// Newest session-mailbox messages (at most 50) and how far each got.
    #[serde(default)]
    pub messages: Vec<action_contract::MessageDelivery>,
    pub lineage_usage: Option<LineageUsage>,
    pub instructions: Option<InstructionProvenance>,
    /// Absent when the attempt has no summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran_with: Option<RanWith>,
    pub requested_permissions: Option<Vec<PermissionScope>>,
    pub effective_permissions: Option<Vec<PermissionScope>>,
    pub terminal: Option<TerminalReplayRef>,
}
/// F5 question inbox (`question-inbox-1`): the owner's human read of agent
/// questions at `GET /api/questions/decisions[/{id}]`. Not a dashboard-read-1
/// envelope; it shares this schema so one pinned digest covers it.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub enum QuestionInboxVersion {
    #[serde(rename = "question-inbox-1")]
    V1,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QuestionKind {
    Question,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QuestionState {
    Pending,
    Answered,
}
/// How a recorded answer reached the asker: the waiting attempt's H4 wait,
/// task-addressed mail for an ended attempt, a verified technical handoff, or
/// the asking supervisor's inbox for a supervisor question.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum QuestionDelivery {
    Wait,
    TaskMail {
        message_id: Uuid,
    },
    SupervisorInbox {
        message_id: Uuid,
    },
    TechnicalHandoff {
        project_id: Uuid,
        task_id: Uuid,
        comment_id: Uuid,
        revision: String,
        source_comment_id: Uuid,
        source_revision: String,
        sha256: String,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QuestionItem {
    pub kind: QuestionKind,
    pub decision_id: Uuid,
    /// The revision `question.answer` must target while pending.
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub decision_revision: String,
    pub state: QuestionState,
    pub project_id: Uuid,
    pub workspace_id: Uuid,
    /// The task the question is about; null for a supervisor question that
    /// names no task.
    pub task_id: Option<Uuid>,
    /// Graph task title; null when the graph is unavailable to this read.
    #[schemars(length(max = 4096))]
    pub task_title: Option<String>,
    /// The agent's exact question text (1..4096 bytes).
    #[schemars(length(min = 1, max = 4096))]
    pub question: String,
    pub asked_at_ms: u64,
    pub expires_at_ms: u64,
    /// Null while pending; answer, answered_at_ms and delivery are set together.
    #[schemars(length(min = 1, max = 16384))]
    pub answer: Option<String>,
    pub answered_at_ms: Option<u64>,
    pub delivery: Option<QuestionDelivery>,
    /// A choice question's creator-defined options in display order; null for
    /// a free-text question. Older servers omit it.
    #[serde(default)]
    #[schemars(length(min = 2, max = 10))]
    pub options: Option<Vec<QuestionOption>>,
    /// The chosen `options[].option_id` once a choice question is answered
    /// (`answer` then holds its label); null otherwise.
    #[serde(default)]
    #[schemars(regex(pattern = "^[a-z0-9][a-z0-9_-]{0,63}$"))]
    pub selected_option_id: Option<String>,
    /// The one exact result revision this question is linked to, if any.
    #[serde(default)]
    pub result: Option<QuestionResultLink>,
    /// Set for a checkpoint question: the result revision it was bound to when
    /// it was asked, and the Results comment that answered it, if one did.
    /// Null for an ordinary question.
    #[serde(default)]
    pub checkpoint: Option<QuestionCheckpoint>,
    /// The supervisor that asked; null for an agent's question. Its inbox
    /// receives the answer.
    #[serde(default)]
    pub asked_by: Option<QuestionAsker>,
    /// The `options[].option_id` the asking supervisor recommends.
    #[serde(default)]
    #[schemars(regex(pattern = "^[a-z0-9][a-z0-9_-]{0,63}$"))]
    pub recommended_option_id: Option<String>,
    /// The supervisor's short reason for its recommendation.
    #[serde(default)]
    #[schemars(length(min = 1, max = 300))]
    pub recommendation_reason: Option<String>,
}
/// The supervisor that asked a question.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QuestionAsker {
    GlobalSupervisor,
    ProjectSupervisor,
}
/// Who may approve a checkpoint question: the supervisor from the owner's
/// unambiguous Results comment, or only the owner's own answer.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointSignoff {
    Comment,
    Explicit,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointCommentOutcome {
    Approved,
    ChangesRequested,
}
/// The result revision a checkpoint question asks the owner to review.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QuestionCheckpoint {
    /// The Results aggregate (`/api/v1/results/{result_id}`).
    pub result_id: Uuid,
    /// The exact report of the reviewed revision.
    pub report_id: Uuid,
    #[schemars(regex(pattern = "^[0-9a-f]{64}$"))]
    pub revision: String,
    pub signoff: CheckpointSignoff,
    /// The answer a supervisor recorded from a Results comment; null when the
    /// question is pending or the owner answered it directly.
    pub comment_answer: Option<CheckpointCommentAnswer>,
}
/// Who said what: the immutable comment revision, its human author, the
/// acting supervisor (null when the owner acted directly) and the outcome.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CheckpointCommentAnswer {
    pub operation_id: Uuid,
    pub outcome: CheckpointCommentOutcome,
    pub comment_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub comment_revision: String,
    pub author_id: Uuid,
    pub acting_user_id: Uuid,
    pub supervisor_actor_id: Option<Uuid>,
    pub recorded_at_ms: u64,
}
/// One creator-defined choice of a question.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QuestionOption {
    #[schemars(regex(pattern = "^[a-z0-9][a-z0-9_-]{0,63}$"))]
    pub option_id: String,
    /// The button text and, once chosen, the recorded answer (1..200 bytes).
    #[schemars(length(min = 1, max = 200))]
    pub label: String,
    /// Exact reapproval scope attached before presentation; choosing another
    /// option or answering in free text does not authorize this scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_approval: Option<QuestionWorkspaceApproval>,
}
/// Workspace authorization offered by one supervisor question choice.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QuestionWorkspaceApproval {
    pub home_project_id: Uuid,
    pub task_id: Uuid,
    pub workspace_id: Uuid,
    pub target_project_id: Uuid,
    pub target_project_revision: u64,
    pub access: String,
}
/// The link from a question to one exact result revision.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QuestionResultLink {
    pub result_id: Uuid,
    #[schemars(regex(pattern = "^[0-9a-f]{64}$"))]
    pub revision: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionInboxPage {
    pub api_version: QuestionInboxVersion,
    pub server_time_ms: u64,
    #[schemars(length(max = 50))]
    pub items: Vec<QuestionItem>,
    #[schemars(length(min = 1, max = 4096))]
    pub next_cursor: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionInboxDetail {
    pub api_version: QuestionInboxVersion,
    pub server_time_ms: u64,
    pub item: QuestionItem,
}
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Response {
    Bootstrap(Envelope<Bootstrap>),
    Overview(Envelope<Overview>),
    Search(Envelope<Search>),
    ProviderUsage(Envelope<Vec<ProviderUsage>>),
    Capacity(Envelope<Capacity>),
    Swarm(Box<Envelope<Swarm>>),
    Sessions(Envelope<Page<SessionSummary>>),
    Session(Box<Envelope<SessionDetail>>),
    SessionOperations(Box<Envelope<SessionOperations>>),
    Projects(Envelope<Page<ProjectRef>>),
    Attention(Envelope<attention::AttentionPage>),
    AttentionDismissal(attention::AttentionDismissal),
    QuestionInbox(QuestionInboxPage),
    QuestionDetail(Box<QuestionInboxDetail>),
    SupervisorActivity(Box<supervisor_activity::SupervisorActivity>),
    SupervisorInbox(Box<supervisor_inbox::SupervisorInboxPage>),
    SupervisorInboxBody(Box<supervisor_inbox::SupervisorInboxBody>),
}
pub fn schema() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(Response)).expect("static schema")
}
pub fn schema_bytes() -> Vec<u8> {
    let mut bytes = serde_json::to_vec_pretty(&schema()).expect("static schema encoding");
    bytes.push(b'\n');
    bytes
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OperationRetention {
    pub minimum_days: u16,
    pub unresolved_indefinite: bool,
    pub retired_ids_indefinite: bool,
}
impl Default for OperationRetention {
    fn default() -> Self {
        Self {
            minimum_days: 90,
            unresolved_indefinite: true,
            retired_ids_indefinite: true,
        }
    }
}

pub mod release_manifest;

#[cfg(unix)]
pub mod files;

#[cfg(unix)]
pub mod bundle;
