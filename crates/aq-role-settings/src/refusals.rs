//! Why the last offer of a task was refused
//! (spec 0014 §6.1): the startup text is over its byte limit, or the
//! environment has no platform text. The offer path records it; the work
//! read lists it as a readiness reason, the way a missing level is listed.
//! One row per task, removed when a later offer of the task composes; the
//! table is a rolling set of the newest `refusals_kept` tasks.
use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case", deny_unknown_fields)]
pub enum OfferRefusal {
    /// A bounded Graph Context omitted relationships; no offer can be composed.
    ContextTruncated,
    /// A schema-3 node cannot serve the selected CLI from a verified bundle.
    NodeHarnessBundleUnavailable {
        machine: String,
        cli: String,
        reason: String,
    },
    #[serde(rename = "node_opencode_route_unavailable")]
    NodeOpenCodeRouteUnavailable {
        node_id: Uuid,
        provider: String,
        model: String,
    },
    /// The assembled startup text is `bytes` long; `limit` is the smaller of
    /// the execution profile's `startup_context_bytes` (`profile_limit`) and
    /// the startup ceiling Setting (`project_ceiling`, so named since before
    /// the ceiling was a Setting; see [`crate::startup`]). `sources` says
    /// where the bytes come from.
    StartupOverLimit {
        bytes: u64,
        limit: u64,
        execution_profile: String,
        profile_limit: u64,
        project_ceiling: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sources: Vec<SourceBytes>,
    },
    /// The server ships no platform text for `environment`.
    PlatformTextMissing {
        environment: String,
    },
    #[serde(rename = "delivery_ancestry_wait")]
    DeliveryAncestry {
        wait: DeliveryAncestryWait,
    },
    SourceObservation {
        reason: SourceFailure,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claim_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stage: Option<String>,
        /// The Git operation the source read was waiting for when it failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        git_operation_id: Option<Uuid>,
        /// aq-git's bounded refusal of that operation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        git_refusal: Option<SourceGitRefusal>,
        /// The exact retained source a replacement's read could not use (task b56041f3).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retained_source: Option<RetainedSource>,
    },
    WorkspaceSourceUnavailable {
        detail: String,
    },
    HostedWorkspaceCapacityUnavailable,
    HostedEnvironmentIdentityConflict {
        environment: String,
    },
    RouteApprovalMissing,
    /// The selected profile cannot expand the actual grant or provision tools.
    RouteToolUnavailable {
        tool: String,
        /// An actionable explanation while `tool` remains a capability ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// Spec 0017 §5.4: `environment` lacks the `missing` labels of the
    /// task's `aq:needs`.
    #[cfg(feature = "project_environments")]
    EnvironmentMissingCapability {
        environment: String,
        missing: Vec<String>,
    },
    /// Spec 0017 §5.4: no node's inventory lists `environment`.
    #[cfg(feature = "project_environments")]
    NoNodeHasEnvironment {
        environment: String,
        /// Task and route capabilities at refusal. Workspace services are
        /// read separately so withdrawing a request takes effect immediately.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        additional_needs: Vec<String>,
    },
    /// A direct child source of the parent commit cannot be mounted. Names
    /// the literal parent path, the exact gitlink, the responsible source and
    /// service, and the next action. `recorded_at_ms` is the last change: an
    /// unchanged refusal is not recorded again.
    SubmoduleSource {
        cause: String,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        required_oid: Option<String>,
        source: String,
        service: String,
        action: String,
    },
    /// The successor of handed-off attempt `predecessor` waits for the
    /// candidate built from its saved work, so nothing starts from the
    /// original base. Names why the candidate is not ready (`reason`), the
    /// responsible service and the next action. `recorded_at_ms` is the last
    /// change: an unchanged hold is not recorded again.
    HandoffCandidateNotReady {
        predecessor: Uuid,
        reason: String,
        service: String,
        action: String,
    },
    /// The task names retained result `result_id` (`git-result:<id>`) as its
    /// verification input, and AQ cannot pin that result's exact head from
    /// central aq-git for the attempt's Git history. `reason` is the server
    /// reason code and `action` the next action. Nothing is published.
    VerificationResultUnavailable {
        result_id: Uuid,
        reason: String,
        action: String,
    },
    /// The task is bound to pull request `pull_request` (`git-pr:<number>`),
    /// and AQ cannot pin that pull request's head from central aq-git for the
    /// attempt's Git history, so no attempt starts without it. `reason` is
    /// the server reason code and `action` the next action.
    PullRequestHeadUnavailable {
        pull_request: u64,
        reason: String,
        action: String,
    },
    /// Node `node_id` has not passed the project's `node_check` for `harness`
    /// in this attempt's sandbox setup: its first qualification job is queued
    /// or running (`output_tail` absent), or the commands failed there, or
    /// could not run, with this output.
    NodeNotQualified {
        node_id: Uuid,
        harness: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tail: Option<String>,
    },
    /// The offer needs more than one slot of node `node_id` provides.
    SlotResourcesShort {
        node_id: Uuid,
        required: SlotResources,
        available: SlotResources,
    },
    /// Node `node_id`'s worker does not register `capability`, which the offer needs
    /// (`leased_branch_v1` for a repair task starting on another task's branch).
    NodeLacksCapability {
        node_id: Uuid,
        capability: String,
    },
}

/// The bytes one source contributes to a startup text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceBytes {
    pub source: String,
    pub bytes: u64,
}

/// What an offer needs from one slot, or what one slot of a node provides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotResources {
    pub cpu_millis: u64,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
}
impl SlotResources {
    pub fn new(cpu_millis: u64, memory_bytes: u64, disk_bytes: u64) -> Self {
        Self {
            cpu_millis,
            memory_bytes,
            disk_bytes,
        }
    }
    /// The refusal when this need exceeds what a slot of `node_id` provides.
    pub fn short_on(self, available: Self, node_id: Uuid) -> Option<OfferRefusal> {
        let short = self.cpu_millis > available.cpu_millis
            || self.memory_bytes > available.memory_bytes
            || self.disk_bytes > available.disk_bytes;
        short.then_some(OfferRefusal::SlotResourcesShort {
            node_id,
            required: self,
            available,
        })
    }
    fn shortfall(self, available: Self) -> String {
        let gib = |bytes: u64| format!("{:.1} GiB ({bytes} bytes)", bytes as f64 / 1073741824.0);
        let mut parts = vec![];
        if self.memory_bytes > available.memory_bytes {
            let (need, have) = (gib(self.memory_bytes), gib(available.memory_bytes));
            parts.push(format!("memory {need} needed, {have} available"));
        }
        if self.cpu_millis > available.cpu_millis {
            let (need, have) = (self.cpu_millis, available.cpu_millis);
            parts.push(format!("cpu {need} millicores needed, {have} available"));
        }
        if self.disk_bytes > available.disk_bytes {
            let (need, have) = (gib(self.disk_bytes), gib(available.disk_bytes));
            parts.push(format!("disk {need} needed, {have} available"));
        }
        parts.join("; ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case", deny_unknown_fields)]
pub enum DeliveryAncestryWait {
    GraphContextIncomplete,
    PrerequisiteIncomplete {
        prerequisite: Uuid,
    },
    /// The completed prerequisite pushed a result that no recorded merge
    /// delivered to the followed branch.
    PrerequisiteNotDelivered {
        prerequisite: Uuid,
    },
    MergeEvidenceUnavailable,
    MainSyncUnavailable,
    MainSyncFailed {
        failure: SourceFailure,
    },
    AncestryUnavailable {
        prerequisite: Uuid,
        merge_sha: String,
        base: String,
    },
    MergeMissingFromBase {
        prerequisite: Uuid,
        merge_sha: String,
        base: String,
    },
    SourceBaseChanged,
}

impl DeliveryAncestryWait {
    fn message(&self) -> String {
        match self {
            Self::GraphContextIncomplete => {
                "the Graph context does not list all prerequisites".into()
            }
            Self::PrerequisiteIncomplete { prerequisite } => {
                format!("Graph prerequisite {prerequisite} is still open")
            }
            Self::PrerequisiteNotDelivered { prerequisite } => format!(
                "Graph prerequisite {prerequisite} is complete but its result is not merged yet"
            ),
            Self::MergeEvidenceUnavailable => "delivery merge evidence could not be read".into(),
            Self::MainSyncUnavailable => {
                "the repository's followed branch could not be refreshed and retained".into()
            }
            Self::MainSyncFailed { failure } => failure.message().into(),
            Self::AncestryUnavailable {
                prerequisite,
                merge_sha,
                base,
            } => format!(
                "ancestry could not be verified for prerequisite {prerequisite} (merge {merge_sha}, retained base {base})"
            ),
            Self::MergeMissingFromBase {
                prerequisite,
                merge_sha,
                base,
            } => format!(
                "retained base {base} does not contain prerequisite {prerequisite}'s merge {merge_sha}"
            ),
            Self::SourceBaseChanged => {
                "the retained export differs from the currently verified source base".into()
            }
        }
    }
}

/// The bounded part of an aq-git refusal recorded with a source failure: the
/// error code (`[a-z0-9_]{1,64}` only), the operation state the response
/// carried (absent when omitted) and, for a parked followed branch, when AQ
/// next asks Git. No adapter message or details.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceGitRefusal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

/// The retained source a replacement (or handoff successor) selected and could not read
/// (task b56041f3): the predecessor attempt, its exact base commit, the retention handle that
/// should hold it, the handle AQ retains that commit again under once the original one lost it,
/// and the predecessor's task branch. Server records only: ids, a commit id and a branch name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetainedSource {
    pub predecessor: Uuid,
    pub commit: String,
    pub retention_handle: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_handle: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_ref: Option<String>,
}
impl RetainedSource {
    /// A full SHA-1 commit id and a bounded branch name without control characters.
    pub fn valid(&self) -> bool {
        let commit = self.commit.len() == 40
            && self
                .commit
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        let task_ref = self.task_ref.as_ref().is_none_or(|r| {
            r.starts_with("refs/heads/") && r.len() <= 255 && !r.chars().any(char::is_control)
        });
        commit && task_ref
    }
    fn branch(&self) -> &str {
        self.task_ref
            .as_deref()
            .unwrap_or("the predecessor's task branch")
    }
    /// What is missing and the recovery AQ supports for `reason`, naming the exact objects.
    /// None for a reason that is not about the retained source itself.
    pub fn explain(&self, reason: SourceFailure) -> Option<String> {
        let (p, c, h, b) = (
            self.predecessor,
            &self.commit,
            self.retention_handle,
            self.branch(),
        );
        let again = match self.recovery_handle {
            Some(r) => format!("AQ retains it again under handle {r}"),
            None => "AQ retains it again".to_owned(),
        };
        Some(match reason {
            SourceFailure::RetainedObjectMismatch => format!(
                "Retention handle {h} does not hold commit {c}, the retained base of attempt {p}. \
                 Once that handle is released, {again} from central aq-git or {b}; a handle \
                 holding another commit is never overwritten (see source.exports.show). Not a \
                 lost base: no fresh=true retry is needed."
            ),
            SourceFailure::RetainedSourceUnrecoverable => format!(
                "Commit {c}, the retained base of attempt {p}, is gone: handle {h} lost it, \
                 central aq-git lacks it and {b} on the remote does not contain it. Push it to \
                 {b} and the next poll retains it again; only if that is impossible, \
                 task.retry with fresh=true starts from the current source."
            ),
            SourceFailure::CommitMismatch | SourceFailure::ExportMismatch => format!(
                "{} Selected commit {c} (retained base of attempt {p}, handle {h}); the work \
                 stays on {b}.",
                reason.message()
            ),
            _ => return None,
        })
    }
}

/// Bounded source diagnostics. No adapter text or repository data is retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceFailure {
    ReadContention,
    GitServiceUnavailable,
    GitReadBusy,
    GitOperationFailed,
    GitTransport,
    GitProtocol,
    SourceDatabase,
    BindingExpired,
    BindingChanged,
    BindingUnverified,
    PolicyChanged,
    CommitMismatch,
    RetainedObjectMismatch,
    ObservationExpired,
    InvalidObservation,
    ExportUnavailable,
    RetentionInspectionUnavailable,
    ExportCapacityBusy,
    ExportMismatch,
    /// A replacement's retained base commit is gone: its retention handle no longer holds it,
    /// and neither central aq-git nor the predecessor's task branch on the remote has it.
    RetainedSourceUnrecoverable,
}

impl SourceFailure {
    pub fn code(self) -> &'static str {
        match self {
            Self::ReadContention => "source_read_contention",
            Self::GitServiceUnavailable => "source_git_service_unavailable",
            Self::GitReadBusy => "source_git_read_busy",
            Self::GitOperationFailed => "source_git_operation_failed",
            Self::GitTransport => "source_git_transport",
            Self::GitProtocol => "source_git_protocol",
            Self::SourceDatabase => "source_database",
            Self::BindingExpired => "source_binding_expired",
            Self::BindingChanged => "source_binding_changed",
            Self::BindingUnverified => "source_binding_unverified",
            Self::PolicyChanged => "source_policy_changed",
            Self::CommitMismatch => "source_commit_mismatch",
            Self::RetainedObjectMismatch => "source_retained_object_mismatch",
            Self::ObservationExpired => "source_observation_expired",
            Self::InvalidObservation => "source_observation_invalid",
            Self::ExportUnavailable => "source_export_unavailable",
            Self::RetentionInspectionUnavailable => "source_retention_inspection_unavailable",
            Self::ExportCapacityBusy => "source_export_capacity_busy",
            Self::ExportMismatch => "source_export_mismatch",
            Self::RetainedSourceUnrecoverable => "source_retained_source_unrecoverable",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::ReadContention => "Source read capacity is temporarily full.",
            Self::GitServiceUnavailable => "The source Git service is unreachable.",
            Self::GitReadBusy => "Git could not complete the source read within its retry budget.",
            Self::GitOperationFailed => {
                "Central Git refused or could not complete the source read this task needs. AQ tries again on each worker poll."
            }
            Self::GitTransport => "Transport to the source Git service failed or timed out.",
            Self::GitProtocol => {
                "The source Git service returned an invalid or uncorrelated response."
            }
            Self::SourceDatabase => {
                "The source observation could not be read from or recorded in the database."
            }
            Self::BindingExpired => "The verified project binding expired while checking source.",
            Self::BindingChanged => "The project binding changed while checking source.",
            Self::BindingUnverified => "The project binding could not be verified again.",
            Self::PolicyChanged => "The configured or installed source policy changed.",
            Self::CommitMismatch => "Git did not verify the exact selected source commit.",
            Self::RetainedObjectMismatch => {
                "The commit this task must restart from no longer matches what central Git holds for it. The task cannot start until that is repaired."
            }
            Self::ObservationExpired => "The source observation expired before it could be used.",
            Self::InvalidObservation => "The source observation is inconsistent.",
            Self::ExportUnavailable => {
                "The source export could not be verified. Check source.exports.show and reconcile any pending operation; AQ rechecks this task automatically."
            }
            Self::RetentionInspectionUnavailable => {
                "Git retention.inspect could not verify the recorded git_operation_id (retention handle). AQ probes that exact handle before retrying assembly; inspect Git load and source.exports.show. After repair, task.retry requests one full recheck. Retained source is unchanged."
            }
            Self::ExportCapacityBusy => {
                "All source export slots are busy. No new reservation was made; AQ rechecks this task automatically."
            }
            Self::ExportMismatch => "The retained source export failed verification.",
            Self::RetainedSourceUnrecoverable => {
                "The replacement's retained base commit can no longer be recovered: its retention handle does not hold it and neither central aq-git nor the predecessor's task branch on the remote has it. AQ holds the task; task.retry with fresh=true starts it from the project's current source."
            }
        }
    }

    /// A refusal of the retained source itself: the selected commit or the handle that should
    /// hold it. Such a refusal names that source ([`RetainedSource`]).
    pub fn about_retained_source(self) -> bool {
        matches!(
            self,
            Self::RetainedObjectMismatch
                | Self::RetainedSourceUnrecoverable
                | Self::CommitMismatch
                | Self::ExportMismatch
        )
    }

    pub fn node_wide(self) -> bool {
        matches!(
            self,
            Self::ReadContention | Self::GitServiceUnavailable | Self::SourceDatabase
        )
    }
}

impl OfferRefusal {
    pub fn code(&self) -> &'static str {
        match self {
            Self::ContextTruncated => "context_truncated",
            Self::NodeHarnessBundleUnavailable { .. } => "node_harness_bundle_unavailable",
            Self::NodeOpenCodeRouteUnavailable { .. } => "node_opencode_route_unavailable",
            Self::StartupOverLimit { .. } => "startup_over_limit",
            Self::PlatformTextMissing { .. } => "platform_text_missing",
            Self::DeliveryAncestry { .. } => "delivery_ancestry_wait",
            Self::SourceObservation { .. } => "source_observation",
            Self::WorkspaceSourceUnavailable { .. } => "workspace_source_unavailable",
            Self::RouteApprovalMissing => "route_approval_missing",
            Self::RouteToolUnavailable { .. } => "route_tool_unavailable",
            Self::HostedWorkspaceCapacityUnavailable => "hosted_workspace_capacity_unavailable",
            Self::HostedEnvironmentIdentityConflict { .. } => {
                "hosted_environment_identity_conflict"
            }
            #[cfg(feature = "project_environments")]
            Self::EnvironmentMissingCapability { .. } => "environment_missing_capability",
            #[cfg(feature = "project_environments")]
            Self::NoNodeHasEnvironment { .. } => "no_node_has_environment",
            Self::SlotResourcesShort { .. } => "slot_resources_short",
            Self::NodeNotQualified { .. } => "node_not_qualified",
            Self::NodeLacksCapability { .. } => "node_lacks_capability",
            Self::SubmoduleSource { .. } => "submodule_source",
            Self::HandoffCandidateNotReady { .. } => "handoff_candidate_not_ready",
            Self::VerificationResultUnavailable { .. } => "verification_result_unavailable",
            Self::PullRequestHeadUnavailable { .. } => "pull_request_head_unavailable",
        }
    }
    /// Which of the two limits is the one exceeded.
    fn limiting(&self) -> &'static str {
        match self {
            Self::StartupOverLimit {
                profile_limit,
                project_ceiling,
                ..
            } if project_ceiling < profile_limit => "project_context_bytes",
            _ => "startup_context_bytes",
        }
    }
    pub fn message(&self) -> String {
        match self {
            Self::NodeHarnessBundleUnavailable {
                machine,
                cli,
                reason,
            } => format!("Waiting for {cli} on machine {machine}: {reason}."),
            Self::NodeOpenCodeRouteUnavailable {
                node_id,
                provider,
                model,
            } => {
                let source = if aq_profiles::roles::magnitude::reserved(model) { "Magnitude" } else { provider };
                format!("AQ skipped node {node_id} because the node does not advertise OpenCode on {source} for model `{model}`.")
            }
            Self::ContextTruncated => "Graph Context is truncated; readiness is unknown.".into(),
            Self::StartupOverLimit {
                bytes,
                limit,
                execution_profile,
                sources,
                ..
            } => {
                let which = match self.limiting() {
                    "project_context_bytes" => "the startup ceiling Setting".to_string(),
                    _ => {
                        format!("startup_context_bytes of execution profile `{execution_profile}`")
                    }
                };
                let largest = (sources.iter().max_by_key(|s| s.bytes))
                    .map(|s| format!(" The largest source is {} ({} bytes).", s.source, s.bytes))
                    .unwrap_or_default();
                format!(
                    "AQ does not offer this task: its startup text is {bytes} bytes, over the limit of {limit} bytes ({which}).{largest} Shorten the task, the role or the project's notes, or raise that limit; an owner retry offers it anyway."
                )
            }
            Self::PlatformTextMissing { environment } => format!(
                "AQ does not offer this task: the server has no platform text for environment `{environment}`, and an agent is not launched without it."
            ),
            Self::DeliveryAncestry { wait } => format!(
                "AQ is waiting to offer this task because {}.",
                wait.message()
            ),
            Self::SourceObservation {
                reason,
                retained_source,
                ..
            } => (retained_source.as_ref())
                .filter(|r| r.valid())
                .and_then(|r| r.explain(*reason))
                .unwrap_or_else(|| reason.message().into()),
            Self::WorkspaceSourceUnavailable { detail } => detail.clone(),
            Self::RouteApprovalMissing => "Check that the level allows automatic routing and a candidate is approved for this route's risk and capabilities in Settings.".into(),
            Self::RouteToolUnavailable { tool, message } => message.clone().unwrap_or_else(|| format!(
                "This route requires {tool}. Check the task's workspace, execution environment and role permissions."
            )),
            Self::HostedEnvironmentIdentityConflict { environment } => format!("AQ has already used {environment} for a different environment definition. An owner must approve a new, unused version of the admitted PostgreSQL 17 image in the project settings."),
            Self::HostedWorkspaceCapacityUnavailable => "AQ is waiting for a Git Home worktree and a multi-UID rootless DockerLocal worker with workspace bind paths and the admitted PostgreSQL 17 template ready on its current boot.".into(),
            #[cfg(feature = "project_environments")]
            Self::EnvironmentMissingCapability {
                environment,
                missing,
            } => format!(
                "AQ does not offer this task: it needs {}, which environment `{environment}` does not provide, and no other environment of the project provides everything it needs. Change the task's needs or the project's environments.",
                missing.join(", ")
            ),
            #[cfg(feature = "project_environments")]
            Self::NoNodeHasEnvironment { environment, .. } => format!(
                "AQ does not offer this task yet: no node lists environment `{environment}` in its inventory. It is offered once a node can run that environment."
            ),
            Self::SubmoduleSource {
                cause,
                path,
                required_oid,
                source,
                service,
                action,
            } => format!(
                "AQ does not offer this task: child source `{path}`{} is blocked ({cause}) at {source}. Responsible: {service}. Next: {action} AQ rechecks the task when the configuration changes.",
                required_oid
                    .as_deref()
                    .map(|oid| format!(" at {oid}"))
                    .unwrap_or_default()
            ),
            Self::HandoffCandidateNotReady {
                predecessor,
                reason,
                service,
                action,
            } => format!(
                "AQ holds this task: the saved work of handed-off attempt {predecessor} is not ready ({reason}), and its successor does not start from the original base. Responsible: {service}. Next: {action} {}",
                if HANDOFF_TERMINAL_REASONS.contains(&reason.as_str()) {
                    "AQ then holds the task as handoff_saved_work_unavailable until an owner retries it with fresh=true."
                } else {
                    "AQ rechecks on each scheduling pass and starts the successor once from the saved work."
                }
            ),
            Self::VerificationResultUnavailable {
                result_id,
                reason,
                action,
            } => format!(
                "AQ holds this task: its verification input, retained result {result_id}, cannot be pinned from central AQ Git ({reason}). AQ does not publish the result to provide it. Next: {action}"
            ),
            Self::PullRequestHeadUnavailable {
                pull_request,
                reason,
                action,
            } => format!(
                "AQ holds this task: it is bound to pull request #{pull_request}, whose head cannot be pinned from central AQ Git ({reason}), so no attempt starts without it. Next: {action}"
            ),
            Self::NodeNotQualified {
                node_id,
                harness,
                output_tail: None,
            } => format!(
                "AQ does not offer this task on node {node_id} yet: the node is running the project's node_check for {harness} first. It is offered there once the check passes."
            ),
            Self::NodeNotQualified {
                node_id, harness, ..
            } => format!(
                "AQ does not offer this task on node {node_id}: the project's node_check failed there for {harness} (output_tail). It runs again when main moves, the node reboots or updates, or node_check or node_check_limit_secs changes; an empty node_check qualifies every node."
            ),
            Self::NodeLacksCapability { node_id, capability } => format!(
                "AQ does not offer this task on node {node_id}: its worker does not register {capability}, which this task's start needs. Another node whose worker registers it gets the task; AQ rechecks when the worker registers again."
            ),
            Self::SlotResourcesShort {
                node_id,
                required,
                available,
            } => format!(
                "AQ does not offer this task on node {node_id}: one of its slots is too small ({}). Lower the task's resource needs or give the node's slots more.",
                required.shortfall(*available)
            ),
        }
    }
    /// The reason as the work view lists it.
    pub fn shown(&self, recorded_at_ms: i64) -> Value {
        let mut shown = serde_json::to_value(self).unwrap_or_else(|_| json!({}));
        shown["message"] = json!(self.message());
        shown["recorded_at_ms"] = json!(recorded_at_ms);
        if let Self::SourceObservation { reason, .. } = self {
            shown["source_code"] = json!(reason.code());
        }
        if matches!(self, Self::StartupOverLimit { .. }) {
            shown["limiting"] = json!(self.limiting());
        }
        if let Self::HandoffCandidateNotReady { reason, .. } = self {
            let (owner, wake) = handoff_wake(reason);
            shown["blocker_owner"] = json!(owner);
            shown["wake_condition"] = json!(wake);
        }
        shown
    }
}

/// Reasons of a handoff hold that can never produce a candidate: the predecessor ended without
/// its saved work, or the candidate operation's stored outcome is final. The replacement
/// assessment turns such a hold into the owner hold `handoff_saved_work_unavailable`.
pub const HANDOFF_TERMINAL_REASONS: [&str; 4] = [
    "predecessor_ended_without_result",
    "saved_source_rejected",
    "candidate_conflicted",
    "candidate_refused",
];

/// Who clears a handoff hold with `reason`, and the event that clears it
/// (`blocker_owner`, `wake_condition`), as task.work names them.
pub fn handoff_wake(reason: &str) -> (&'static str, &'static str) {
    match reason {
        "predecessor_result_missing" => ("aq_worker", "predecessor_result_recorded"),
        "predecessor_not_started" => ("project_owner", "owner_retry_authorized"),
        "saved_source_unconfirmed" => ("aq_worker", "saved_source_retained"),
        "candidate_service_unavailable" => ("aq_git", "candidate_service_restored"),
        r if HANDOFF_TERMINAL_REASONS.contains(&r) => ("project_owner", "owner_retry_authorized"),
        // saved_source_task_mismatch, candidate_receipt_invalid and any later code.
        _ => ("aq_operator", "handoff_evidence_repaired"),
    }
}

/// What a failed startup assembly means for the offer. `None` for a failure
/// that is not about the documents (an empty task or role text), which the
/// offer path refuses without a reason of this kind.
pub fn of_startup(
    error: &aq_profiles::roles::StartupError,
    execution: &aq_profiles::roles::Execution,
    project_ceiling: u64,
    environment: &str,
) -> Option<OfferRefusal> {
    use aq_profiles::roles::{StartupError, StartupPart};
    match error {
        StartupError::OverLimit {
            bytes,
            limit,
            parts,
        } => Some(OfferRefusal::StartupOverLimit {
            bytes: *bytes,
            limit: *limit,
            execution_profile: execution.id.clone(),
            profile_limit: execution.limits.startup_context_bytes,
            project_ceiling,
            sources: (parts.iter())
                .map(|(part, bytes)| SourceBytes {
                    source: part.label().into(),
                    bytes: *bytes,
                })
                .collect(),
        }),
        StartupError::Empty(StartupPart::Platform) => Some(OfferRefusal::PlatformTextMissing {
            environment: environment.into(),
        }),
        StartupError::Empty(_) => None,
    }
}
/// The prefix of [`OfferRefusal::refusal`].
const REFUSED: &str = "offer_refused";
/// Whether `reason` is an [`OfferRefusal::refusal`]: the offer path skips
/// the task and goes on with the next.
pub fn is_refusal(reason: &str) -> bool {
    reason.starts_with(REFUSED)
}
/// The code of an [`OfferRefusal::refusal`] text.
pub fn refusal_code(reason: &str) -> Option<&str> {
    let rest = reason.strip_prefix(REFUSED)?.strip_prefix(' ')?;
    rest.split_once(':').map(|(code, _)| code)
}
impl OfferRefusal {
    /// The refusal text of the offer path.
    pub fn refusal(&self) -> String {
        format!("{REFUSED} {}: {}", self.code(), self.message())
    }
}

#[derive(Clone, Copy)]
pub struct RefusedTask {
    pub task: Uuid,
    pub project: Uuid,
}

/// Record the refusal of `task`'s offer, replacing an earlier one, and keep
/// the newest `refusals_kept` tasks. A failure only logs: the offer is
/// refused either way.
pub async fn record(pool: &PgPool, task: RefusedTask, refusal: &OfferRefusal, now_ms: i64) {
    if let Err(error) = store(pool, task, refusal, now_ms).await {
        tracing::warn!(task=%task.task, %error, "the offer refusal was not recorded");
    }
}
async fn store(
    pool: &PgPool,
    subject: RefusedTask,
    refusal: &OfferRefusal,
    now_ms: i64,
) -> Result<()> {
    let kept = crate::settings(pool).await?.limits.refusals_kept;
    let mut tx = pool.begin().await?;
    record_in(&mut tx, subject, refusal, now_ms, kept).await?;
    Ok(tx.commit().await?)
}

/// Record a refusal in the caller's transaction when it also owns a decision on it.
pub async fn record_in(
    tx: &mut Transaction<'_, Postgres>,
    subject: RefusedTask,
    refusal: &OfferRefusal,
    now_ms: i64,
    kept: u32,
) -> Result<()> {
    let RefusedTask { task, project } = subject;
    if matches!(
        refusal,
        OfferRefusal::SourceObservation {
            reason: SourceFailure::BindingChanged | SourceFailure::PolicyChanged,
            ..
        }
    ) {
        // A concurrent settings edit invalidates this observation. The next
        // poll evaluates current policy; it must not become task readiness.
        sqlx::query("DELETE FROM task_offer_refusals WHERE task_id=$1 AND project_id=$2 AND refusal->>'code'='source_observation' AND refusal->>'reason' IN ('binding_changed','policy_changed')")
            .bind(task).bind(project).execute(&mut **tx).await?;
        return Ok(());
    }
    let value = serde_json::to_value(refusal).map_err(|_| crate::Error::Internal)?;
    sqlx::query(
        "INSERT INTO task_offer_refusals(task_id,project_id,refusal,recorded_at_ms) VALUES($1,$2,$3,$4)
         ON CONFLICT(task_id) DO UPDATE SET project_id=EXCLUDED.project_id,refusal=EXCLUDED.refusal,recorded_at_ms=EXCLUDED.recorded_at_ms
         WHERE (task_offer_refusals.project_id,task_offer_refusals.refusal)
            IS DISTINCT FROM (EXCLUDED.project_id,EXCLUDED.refusal)",
    )
    .bind(task)
    .bind(project)
    .bind(value)
    .bind(now_ms)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "DELETE FROM task_offer_refusals WHERE task_id NOT IN
         (SELECT task_id FROM task_offer_refusals ORDER BY recorded_at_ms DESC,task_id LIMIT $1)",
    )
    .bind(i64::from(kept))
    .execute(&mut **tx)
    .await?;
    Ok(())
}
/// A later offer of `task` composed: nothing to show. A failure only logs;
/// the next composed offer clears it.
pub async fn clear(pool: &PgPool, task: Uuid) {
    clear_matching(pool, task, true).await;
}

/// Composition resolves startup refusals. Keep an ancestry wait until the
/// current Graph prerequisites and the exact export pass the publication fence,
/// and keep source, slot, hosted workspace, handoff candidate and verification
/// result and pull request head refusals until publication (the handoff hold also clears once its candidate is ready).
pub async fn clear_after_compose(pool: &PgPool, task: Uuid) {
    clear_matching(pool, task, false).await;
}

async fn clear_matching(pool: &PgPool, task: Uuid, include_ancestry: bool) {
    let cleared = sqlx::query("DELETE FROM task_offer_refusals WHERE task_id=$1 AND ($2 OR refusal->>'code' NOT IN ('delivery_ancestry_wait','slot_resources_short','node_not_qualified','source_observation','hosted_workspace_capacity_unavailable','workspace_source_unavailable','submodule_source','handoff_candidate_not_ready','verification_result_unavailable','pull_request_head_unavailable'))")
        .bind(task)
        .bind(include_ancestry)
        .execute(pool)
        .await;
    if let Err(error) = cleared {
        tracing::warn!(%task, %error, "the offer refusal was not cleared");
    }
}
/// An owner's retry of `task` while its last offer is refused
/// `startup_over_limit`: record the override (the offer path then bounds the
/// startup text only by what a renderer delivers) and remove the refusal, in
/// one transaction. `false`, nothing recorded, when the task has no such
/// refusal (and this operation did not record the override). A later retry
/// replaces the reason.
pub async fn override_startup(
    pool: &PgPool,
    task: Uuid,
    owner: StartupOverride<'_>,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let held = sqlx::query("DELETE FROM task_offer_refusals WHERE task_id=$1 AND refusal->>'code'='startup_over_limit'")
        .bind(task)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if held == 0 {
        // A repeat of the operation that recorded the override is still it.
        return Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM task_startup_overrides WHERE task_id=$1 AND operation_id=$2)",
        )
        .bind(task)
        .bind(owner.operation_id)
        .fetch_one(pool)
        .await?);
    }
    sqlx::query(
        "INSERT INTO task_startup_overrides(task_id,operation_id,reason,actor,recorded_at_ms) VALUES($1,$2,$3,$4,$5)
         ON CONFLICT(task_id) DO UPDATE SET operation_id=EXCLUDED.operation_id,reason=EXCLUDED.reason,actor=EXCLUDED.actor,recorded_at_ms=EXCLUDED.recorded_at_ms",
    )
    .bind(task)
    .bind(owner.operation_id)
    .bind(owner.reason)
    .bind(owner.actor)
    .bind(owner.recorded_at_ms)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}
/// Who overrode a startup limit, when, and why.
#[derive(Debug, Clone, Copy)]
pub struct StartupOverride<'a> {
    pub operation_id: Uuid,
    pub reason: &'a str,
    pub actor: &'a str,
    pub recorded_at_ms: i64,
}
/// Whether an owner's retry overrode the startup limit of `task`. A failed
/// read (a store older than the override table) is no override.
pub async fn startup_overridden(pool: &PgPool, task: Uuid) -> bool {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM task_startup_overrides WHERE task_id=$1)")
        .bind(task)
        .fetch_one(pool)
        .await
        .unwrap_or(false)
}
/// The recorded refusal of `task`, as the work view lists it. A failed read
/// and a row this version cannot read both show nothing.
pub async fn shown(pool: &PgPool, task: Uuid) -> Option<Value> {
    let row: Option<(Value, i64)> =
        sqlx::query_as("SELECT refusal,recorded_at_ms FROM task_offer_refusals WHERE task_id=$1")
            .bind(task)
            .fetch_optional(pool)
            .await
            .ok()?;
    let (refusal, at) = row?;
    let refusal: OfferRefusal = serde_json::from_value(refusal).ok()?;
    Some(refusal.shown(at))
}

#[cfg(test)]
mod tests {
    #[test]
    fn handoff_candidate_hold_names_reason_service_action_and_last_change() {
        let predecessor = uuid::Uuid::new_v4();
        let hold = super::OfferRefusal::HandoffCandidateNotReady {
            predecessor,
            reason: "saved_source_unconfirmed".into(),
            service: "aq-server source retention".into(),
            action: "Confirm the saved checkpoint's central retention.".into(),
        };
        let shown = hold.shown(42);
        assert_eq!(shown["code"], "handoff_candidate_not_ready");
        assert_eq!(shown["predecessor"], serde_json::json!(predecessor));
        assert_eq!(shown["reason"], "saved_source_unconfirmed");
        assert_eq!(shown["service"], "aq-server source retention");
        assert_eq!(shown["recorded_at_ms"], 42);
        assert_eq!(shown["blocker_owner"], "aq_worker");
        assert_eq!(shown["wake_condition"], "saved_source_retained");
        let message = shown["message"].as_str().unwrap();
        assert!(
            message.contains("not start from the original base"),
            "{message}"
        );
        assert!(message.contains("Next: Confirm"), "{message}");
        assert!(super::is_refusal(&hold.refusal()));
        assert_eq!(
            serde_json::from_value::<super::OfferRefusal>(serde_json::to_value(&hold).unwrap())
                .unwrap(),
            hold
        );
    }

    #[test]
    fn every_handoff_hold_names_its_owner_and_clearing_event() {
        for (reason, owner, wake) in [
            (
                "predecessor_result_missing",
                "aq_worker",
                "predecessor_result_recorded",
            ),
            (
                "saved_source_unconfirmed",
                "aq_worker",
                "saved_source_retained",
            ),
            (
                "candidate_service_unavailable",
                "aq_git",
                "candidate_service_restored",
            ),
            (
                "saved_source_task_mismatch",
                "aq_operator",
                "handoff_evidence_repaired",
            ),
            (
                "candidate_receipt_invalid",
                "aq_operator",
                "handoff_evidence_repaired",
            ),
            (
                "predecessor_not_started",
                "project_owner",
                "owner_retry_authorized",
            ),
            (
                "predecessor_ended_without_result",
                "project_owner",
                "owner_retry_authorized",
            ),
            (
                "saved_source_rejected",
                "project_owner",
                "owner_retry_authorized",
            ),
            (
                "candidate_conflicted",
                "project_owner",
                "owner_retry_authorized",
            ),
            (
                "candidate_refused",
                "project_owner",
                "owner_retry_authorized",
            ),
        ] {
            let hold = super::OfferRefusal::HandoffCandidateNotReady {
                predecessor: uuid::Uuid::nil(),
                reason: reason.into(),
                service: "s".into(),
                action: "a.".into(),
            };
            let shown = hold.shown(1);
            assert_eq!(shown["blocker_owner"], owner, "{reason}");
            assert_eq!(shown["wake_condition"], wake, "{reason}");
            let message = shown["message"].as_str().unwrap();
            let terminal = super::HANDOFF_TERMINAL_REASONS.contains(&reason);
            assert_eq!(message.contains("fresh=true"), terminal, "{message}");
        }
    }

    #[test]
    fn verification_result_hold_names_the_result_reason_and_action() {
        let result_id = uuid::Uuid::new_v4();
        let hold = super::OfferRefusal::VerificationResultUnavailable {
            result_id,
            reason: "retained_source_lost".into(),
            action: "Re-upload the exact checkpoint.".into(),
        };
        let shown = hold.shown(7);
        assert_eq!(shown["code"], "verification_result_unavailable");
        assert_eq!(shown["result_id"], serde_json::json!(result_id));
        assert_eq!(shown["reason"], "retained_source_lost");
        assert_eq!(shown["recorded_at_ms"], 7);
        let message = shown["message"].as_str().unwrap();
        assert!(message.contains(&result_id.to_string()), "{message}");
        assert!(message.contains("does not publish"), "{message}");
        assert!(super::is_refusal(&hold.refusal()));
        assert_eq!(
            serde_json::from_value::<super::OfferRefusal>(serde_json::to_value(&hold).unwrap())
                .unwrap(),
            hold
        );
    }

    #[test]
    fn pull_request_head_hold_names_the_pull_request_reason_and_action() {
        let hold = super::OfferRefusal::PullRequestHeadUnavailable {
            pull_request: 585,
            reason: "head_unavailable".into(),
            action: "Restore the branch.".into(),
        };
        let shown = hold.shown(9);
        assert_eq!(shown["code"], "pull_request_head_unavailable");
        assert_eq!(shown["pull_request"], 585);
        assert_eq!(shown["reason"], "head_unavailable");
        assert_eq!(shown["action"], "Restore the branch.");
        assert_eq!(shown["recorded_at_ms"], 9);
        let message = shown["message"].as_str().unwrap();
        assert!(message.contains("#585"), "{message}");
        assert!(message.contains("no attempt starts"), "{message}");
        assert!(super::is_refusal(&hold.refusal()));
        assert_eq!(
            serde_json::from_value::<super::OfferRefusal>(serde_json::to_value(&hold).unwrap())
                .unwrap(),
            hold
        );
    }

    use super::{OfferRefusal, SourceBytes};

    #[test]
    fn the_reason_names_both_numbers_and_the_limit_that_was_exceeded() {
        let over = |profile_limit: u64, project_ceiling: u64| OfferRefusal::StartupOverLimit {
            bytes: 9000,
            limit: profile_limit.min(project_ceiling),
            execution_profile: "sandbox".into(),
            profile_limit,
            project_ceiling,
            sources: vec![
                SourceBytes {
                    source: "role".into(),
                    bytes: 100,
                },
                SourceBytes {
                    source: "project notes".into(),
                    bytes: 8000,
                },
            ],
        };
        let shown = over(4096, 1 << 20).shown(7);
        assert_eq!(shown["code"], "startup_over_limit");
        assert_eq!(
            (shown["bytes"].as_u64(), shown["limit"].as_u64()),
            (Some(9000), Some(4096))
        );
        assert_eq!(shown["limiting"], "startup_context_bytes");
        assert_eq!(shown["sources"][1]["source"], "project notes");
        assert_eq!(shown["sources"][1]["bytes"], 8000);
        assert_eq!(shown["execution_profile"], "sandbox");
        assert_eq!(shown["recorded_at_ms"], 7);
        let message = shown["message"].as_str().unwrap();
        assert!(
            message.contains("9000 bytes") && message.contains("4096 bytes"),
            "{message}"
        );
        assert!(message.contains("startup_context_bytes of execution profile `sandbox`"));
        assert!(message.contains("largest source is project notes (8000 bytes)"));
        assert!(message.len() <= 512, "{}", message.len());
        let shown = over(8192, 2048).shown(7);
        assert_eq!(shown["limiting"], "project_context_bytes");
        assert!(
            shown["message"]
                .as_str()
                .unwrap()
                .contains("startup ceiling Setting")
        );
        let missing = OfferRefusal::PlatformTextMissing {
            environment: "lab".into(),
        };
        assert_eq!(missing.shown(1)["code"], "platform_text_missing");
        assert!(missing.message().contains("environment `lab`"));
    }

    #[test]
    fn source_capacity_is_specific_and_legacy_export_failures_remain_readable() {
        use super::SourceFailure;
        let legacy: OfferRefusal = serde_json::from_value(serde_json::json!({
            "code":"source_observation", "reason":"export_unavailable"
        }))
        .unwrap();
        assert!(legacy.message().contains("source.exports.show"));
        let busy = OfferRefusal::SourceObservation {
            reason: SourceFailure::ExportCapacityBusy,
            claim_id: None,
            stage: None,
            git_operation_id: None,
            git_refusal: None,
            retained_source: None,
        };
        assert_eq!(busy.shown(7)["reason"], "export_capacity_busy");
        assert!(busy.message().contains("No new reservation"));
        assert_eq!(
            SourceFailure::ExportCapacityBusy.code(),
            "source_export_capacity_busy"
        );
    }

    /// Task b56041f3: a refused retained source names the exact commit, handle and task branch
    /// and the recovery AQ supports, not a fresh start, unless the base is gone everywhere.
    #[test]
    fn a_refused_retained_source_names_the_exact_object_and_its_recovery() {
        use super::{OfferRefusal, RetainedSource, SourceFailure};
        use uuid::Uuid;
        let (predecessor, handle, again) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let commit = "18f8fa484f6d4a9509648918f8c05c064b883a9f";
        let retained = RetainedSource {
            predecessor,
            commit: commit.into(),
            retention_handle: handle,
            recovery_handle: Some(again),
            task_ref: Some("refs/heads/aq/27ccd63b".into()),
        };
        let refusal = |reason| OfferRefusal::SourceObservation {
            reason,
            claim_id: None,
            stage: Some("initial source read".into()),
            git_operation_id: None,
            git_refusal: None,
            retained_source: Some(retained.clone()),
        };
        let mismatch = refusal(SourceFailure::RetainedObjectMismatch).message();
        for named in [
            commit,
            &handle.to_string(),
            &again.to_string(),
            &predecessor.to_string(),
            "refs/heads/aq/27ccd63b",
        ] {
            assert!(mismatch.contains(named), "{named}: {mismatch}");
        }
        assert!(mismatch.contains("Not a lost base"), "{mismatch}");
        let gone = refusal(SourceFailure::RetainedSourceUnrecoverable).message();
        assert!(
            gone.contains(commit) && gone.contains("Push it to"),
            "{gone}"
        );
        assert!(gone.contains("task.retry with fresh=true"), "{gone}");
        // The work view bounds a reason's message to 512 characters, with the longest names.
        let mut longest = retained.clone();
        longest.task_ref = Some(format!("refs/heads/aq/{}", Uuid::new_v4()));
        for reason in [
            SourceFailure::RetainedObjectMismatch,
            SourceFailure::RetainedSourceUnrecoverable,
            SourceFailure::CommitMismatch,
            SourceFailure::ExportMismatch,
        ] {
            let text = longest.explain(reason).unwrap();
            assert!(text.chars().count() <= 512, "{reason:?}: {}", text.len());
        }
        // The stored form round-trips; a row without the field still reads.
        let stored = serde_json::to_value(refusal(SourceFailure::RetainedObjectMismatch)).unwrap();
        assert_eq!(stored["retained_source"]["commit"], commit);
        let read: OfferRefusal = serde_json::from_value(stored).unwrap();
        assert_eq!(read.message(), mismatch);
        let legacy: OfferRefusal = serde_json::from_value(serde_json::json!({
            "code":"source_observation", "reason":"retained_object_mismatch"
        }))
        .unwrap();
        assert_eq!(
            legacy.message(),
            SourceFailure::RetainedObjectMismatch.message()
        );
        // An invalid record falls back to the bounded message.
        let mut forged = retained.clone();
        forged.commit = "not a commit".into();
        let shown = OfferRefusal::SourceObservation {
            reason: SourceFailure::RetainedObjectMismatch,
            claim_id: None,
            stage: None,
            git_operation_id: None,
            git_refusal: None,
            retained_source: Some(forged),
        };
        assert_eq!(
            shown.message(),
            SourceFailure::RetainedObjectMismatch.message()
        );
    }

    #[test]
    fn an_unqualified_node_shows_its_output_tail_beside_a_bounded_message() {
        let node = uuid::Uuid::new_v4();
        let pending = OfferRefusal::NodeNotQualified {
            node_id: node,
            harness: "claude".into(),
            output_tail: None,
        };
        let shown = pending.shown(3);
        assert_eq!(shown["code"], "node_not_qualified");
        assert!(shown.get("output_tail").is_none(), "{shown}");
        let failed = OfferRefusal::NodeNotQualified {
            node_id: node,
            harness: "claude".into(),
            output_tail: Some("x".repeat(4096)),
        };
        let shown = failed.shown(4);
        assert_eq!(shown["output_tail"].as_str().unwrap().len(), 4096);
        for refusal in [pending, failed] {
            assert!(refusal.message().len() <= 512, "{}", refusal.message());
        }
    }

    #[test]
    fn a_slot_too_small_for_the_memory_names_memory_and_both_values() {
        use super::SlotResources;
        let slot = |memory_bytes| SlotResources::new(2000, memory_bytes, 1 << 30);
        let node = uuid::Uuid::new_v4();
        let (needed, offered) = (slot(6 << 30), slot(4 << 30));
        assert_eq!(offered.short_on(offered, node), None);
        let refusal = needed.short_on(offered, node).unwrap();
        let shown = refusal.shown(7);
        assert_eq!(shown["code"], "slot_resources_short");
        assert_eq!(shown["node_id"], node.to_string());
        assert_eq!(shown["required"]["memory_bytes"], 6u64 << 30);
        assert_eq!(shown["available"]["memory_bytes"], 4u64 << 30);
        let message = refusal.message();
        assert!(
            message.contains(&format!("node {node}"))
                && message.contains(
                    "memory 6.0 GiB (6442450944 bytes) needed, 4.0 GiB (4294967296 bytes) available"
                ),
            "{message}"
        );
        assert!(
            !message.contains("cpu") && !message.contains("disk"),
            "{message}"
        );
    }
    #[test]
    fn git_history_refusals_keep_the_capability_separate_from_the_explanation() {
        let legacy: super::OfferRefusal = serde_json::from_value(serde_json::json!({
            "code":"route_tool_unavailable","tool":"git_history"
        }))
        .unwrap();
        assert!(legacy.message().contains("This route requires git_history"));
        let refusal = super::OfferRefusal::RouteToolUnavailable {
            tool: "git_history".into(),
            message: Some(
                "Approve the branch in Home allowed_refs with project.binding.refs.add".into(),
            ),
        };
        let shown = refusal.shown(7);
        assert_eq!(shown["tool"], "git_history");
        assert_eq!(shown["message"], refusal.message());
        assert_eq!(shown["recorded_at_ms"], 7);
        assert_eq!(
            serde_json::from_value::<super::OfferRefusal>(serde_json::to_value(&refusal).unwrap())
                .unwrap(),
            refusal
        );
    }
}
