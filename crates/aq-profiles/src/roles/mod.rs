//! Roles and profiles (spec 0014): a role, an intelligence profile and an
//! execution profile, each one Markdown document, compiled together into an
//! immutable content-addressed [`Snapshot`]. Pure: no database, HTTP or I/O.
//!
//! The document grammar is specified in the crate README.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod defaults;
pub mod magnitude;
mod markdown;
mod permissions;
mod selection;
mod startup;
#[cfg(test)]
mod tests;
mod validate;

pub use defaults::{default_documents, platform_text};
pub use markdown::{ParseError, parse_execution, parse_intelligence, parse_role};
pub use permissions::{RequestedPermissions, requested_permissions};
pub use selection::{
    Launch, LaunchRetryBackoff, ResolveError, SelectionDefaults, SelectionOverrides,
    drop_removed_keys,
};
pub use startup::{
    StartupError, StartupInput, StartupPart, StartupText, assemble_startup, describe_breakdown,
};
pub use validate::{
    DocumentLimits, DocumentSet, Problem, ProblemReason, Snapshot, SourceDocument, compile,
    validate,
};

/// The harnesses an execution profile or candidate may name (spec 0014 §5.3):
/// the harnesses of the vendored harness catalog (spec 0022 §1), [`GEMINI`]
/// and [`FIXTURE`]. A unit test keeps this list equal to the catalog's names
/// and those two.
pub const HARNESSES: [&str; 6] = [
    "claude",
    "codex",
    GEMINI,
    "opencode",
    "antigravity",
    FIXTURE,
];
/// The one harness without an executor, so without a catalog entry: it
/// accepts only its own reasoning setting and any provider.
const GEMINI: &str = "gemini";
/// The deterministic test harness (aq-worker `aq_handoff_note::harness::FIXTURE_HARNESS`):
/// Claude's docker-local adapter running the template image's own CLI. It has no
/// catalog entry, so no bundle, and only a node whose configuration declares it is
/// offered it. Like [`GEMINI`] it accepts only its own reasoning setting.
pub const FIXTURE: &str = "fixture";
/// The one source operation a profile permission names. It is scoped to the
/// project's repository; it is not an agent grant, so `aq-agent-grants` does
/// not list it.
pub const SOURCE_WRITE: &str = "source.write";
/// The most startup text a renderer delivers, whatever a profile asks for.
pub const MAX_STARTUP_BYTES: usize = 1_048_576;

/// Whether a role may list `operation`: the agent-grant vocabulary
/// (`aq_agent_grants::op::ALL`) and [`SOURCE_WRITE`].
pub fn operation_known(operation: &str) -> bool {
    aq_agent_grants::grantable(operation) || operation == SOURCE_WRITE
}
/// Whether `harness` accepts the reasoning `effort` of a candidate. This is
/// exactly the table the worker launches with: the catalog's reasoning levels
/// (aq-worker `reasoning.rs`). A value outside it is refused by the worker by
/// name, so a document naming it is refused here. Every harness accepts
/// `default`, its own setting.
pub fn harness_supports(harness: &str, effort: &str) -> bool {
    match aq_harness_catalog::catalog().harness(harness) {
        Some(entry) => entry.reasoning_levels.iter().any(|level| level == effort),
        None => matches!(harness, GEMINI | FIXTURE) && effort == "default",
    }
}
/// Profile compilation and selection apply the same server retirement policy.
pub fn model_allowed(harness: &str, model: &str) -> bool {
    // Worker catalog 0.1.2 still records these retired API-key model IDs.
    if harness == "antigravity"
        && matches!(
            model,
            "gemini-3.8-flash-high"
                | "gemini-3.8-flash-medium"
                | "gemini-3.8-flash-low"
                | "gemini-3.7-flash-high"
                | "gemini-3.7-flash-medium"
                | "gemini-3.7-flash-low"
                | "gemini-3.6-flash-high"
                | "gemini-3.6-flash-medium"
                | "gemini-3.6-flash-low"
                | "gemini-3.1-pro-high"
                | "gemini-3.1-pro-low"
        )
    {
        return false;
    }
    aq_harness_catalog::catalog()
        .harness(harness)
        .and_then(|h| h.model_constraints.allowed_models.as_ref())
        .is_none_or(|models| models.iter().any(|m| m == model))
}
/// A harness whose catalog routes all name one provider runs only that
/// provider's models: Claude Anthropic, Codex OpenAI and Antigravity Google
/// (the pairing manual sessions already apply). Other harnesses, such as
/// OpenCode with its OpenAI and Ollama routes, take any provider.
pub fn provider_fits_harness(provider: &str, harness: &str) -> bool {
    let Some(entry) = aq_harness_catalog::catalog().harness(harness) else {
        return true;
    };
    let mut providers = entry.routes.iter().map(|route| route.provider.as_str());
    match providers.next() {
        Some(only) if providers.all(|other| other == only) => provider == only,
        _ => true,
    }
}

/// Which of the three documents a text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Role,
    Intelligence,
    Execution,
}
impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Role => "role",
            Self::Intelligence => "intelligence profile",
            Self::Execution => "execution profile",
        }
    }
}

/// What kind of work the agent does (spec 0014 §5.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Role {
    pub id: String,
    pub name: String,
    pub description: String,
    /// The id of the execution profile this role runs under.
    pub execution: String,
    /// AQ operations, without scope: see [`requested_permissions`].
    pub operations: Vec<String>,
    pub enabled: bool,
    /// The text under `## Role`.
    pub role_md: String,
    /// The text under `## Rules`; empty when the document has none.
    pub rules_md: String,
}

/// One model an intelligence profile may run, with its reasoning effort
/// stated directly (spec 0014 §5.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub provider: String,
    pub model: String,
    pub reasoning: String,
    pub harnesses: Vec<String>,
    /// Optional approval of this exact model, effort and harness for qualified routes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<RoutingApproval>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingApproval {
    pub max_risk: String,
    pub capabilities: Vec<String>,
}

impl RoutingApproval {
    fn check(&self, harnesses: &[String]) -> Result<(), &'static str> {
        if harnesses.len() != 1 {
            return Err("a routing approval requires exactly one harness");
        }
        if !matches!(
            self.max_risk.as_str(),
            "low" | "medium" | "high" | "very_high"
        ) {
            return Err("max_risk must be low, medium, high or very_high");
        }
        let mut seen = std::collections::BTreeSet::new();
        if self.capabilities.len() > 12
            || self.capabilities.iter().any(|name| {
                name.len() > 32
                    || !name.starts_with(|c: char| c.is_ascii_lowercase())
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                    || !seen.insert(name)
            })
        {
            return Err("expected up to 12 distinct capabilities matching [a-z][a-z0-9_]{0,31}");
        }
        Ok(())
    }
}
impl Candidate {
    /// A stable identity derived from the content, for selection records. It
    /// does not change when candidates are reordered; it is unique within a
    /// valid profile.
    pub fn derived_id(&self) -> String {
        format!("{}:{}:{}", self.provider, self.model, self.reasoning)
    }
}

/// How capable a model the work needs (spec 0014 §5.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intelligence {
    pub id: String,
    pub name: String,
    pub description: String,
    /// False reserves this level for explicit assignment. Omit the default
    /// from serialized snapshots to preserve existing role digests.
    #[serde(
        default = "automatic_by_default",
        skip_serializing_if = "automatic_enabled"
    )]
    pub automatic_routing: bool,
    /// In preference order.
    pub candidates: Vec<Candidate>,
    /// The keys stated under `## Selection`; the rest are the defaults.
    #[serde(default, skip_serializing_if = "SelectionOverrides::is_empty")]
    pub selection: SelectionOverrides,
}

fn automatic_by_default() -> bool {
    true
}
fn automatic_enabled(enabled: &bool) -> bool {
    *enabled
}

/// The four consistent settings of [`crate::ExecutionConfinement`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Confinement {
    /// The harness always runs in a node-owned sandbox container.
    Container,
    /// A container is permitted, not required.
    ContainerPermitted,
    /// Native confinement only; a container is denied.
    Native,
    /// Native confinement is required.
    NativeRequired,
}
impl Confinement {
    pub const ALL: [Self; 4] = [
        Self::Container,
        Self::ContainerPermitted,
        Self::Native,
        Self::NativeRequired,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::Container => "container",
            Self::ContainerPermitted => "container-permitted",
            Self::Native => "native",
            Self::NativeRequired => "native-required",
        }
    }
    /// The value the worker receives.
    pub fn execution_confinement(self) -> crate::ExecutionConfinement {
        let (permit_container, require_native, require_container) = match self {
            Self::Container => (true, false, true),
            Self::ContainerPermitted => (true, false, false),
            Self::Native => (false, false, false),
            Self::NativeRequired => (false, true, false),
        };
        crate::ExecutionConfinement {
            permit_container,
            require_native,
            require_container,
        }
    }
}

/// The limits of one attempt under an execution profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub wall_time_ms: u64,
    pub memory_bytes: u64,
    pub cpu_millis: u64,
    pub process_limit: u64,
    pub startup_context_bytes: u64,
    pub max_output_tokens: u64,
    /// How long a running agent's session host keeps going while its worker is
    /// away (restarting or down); 0 means until the grant deadline. Omitted
    /// when 0, so profiles stored before the limit keep their digests.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub worker_absence_ms: u64,
}
fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Where and how the harness runs (spec 0014 §5.3). It names no project and
/// carries no permissions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Execution {
    pub id: String,
    pub name: String,
    pub description: String,
    pub harnesses: Vec<String>,
    #[cfg(not(feature = "project_environments"))]
    pub environment: String,
    /// Spec 0017 §5.3: pins one environment; absent (the normal case), the
    /// attempt runs where the project's environment rule places it.
    #[cfg(feature = "project_environments")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    pub confinement: Confinement,
    /// Credential profile per harness.
    pub credentials: BTreeMap<String, String>,
    pub limits: Limits,
}

impl Execution {
    /// Environments this profile pins, or an empty slice if project placement decides.
    pub fn pinned_environments(&self) -> &[String] {
        #[cfg(feature = "project_environments")]
        {
            self.environment.as_slice()
        }
        #[cfg(not(feature = "project_environments"))]
        {
            std::slice::from_ref(&self.environment)
        }
    }
}
