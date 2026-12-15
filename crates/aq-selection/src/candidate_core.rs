//! One subject-neutral candidate evaluator. Domain wrappers own admission facts.
use crate::validate::fresh;
use crate::*;
use aq_profiles::SelectionPolicy;
use aq_session_protocol::require_capabilities;
mod composition;
mod observations;
use composition::Composition;
use observations::availability;
pub(crate) use observations::influencing_expiry;
pub(crate) enum ObservationTarget {
    Worker {
        node_id: uuid::Uuid,
        boot_id: uuid::Uuid,
    },
    CentralInstallation,
}
/// One prepared launch: a startup text for a harness and environment.
pub(crate) struct CoreLaunch<'a> {
    pub digest: &'a Digest,
    pub harness: &'a str,
    pub environment: &'a str,
    pub context_limit_bytes: u64,
    pub startup_bytes: u64,
}
/// One candidate of an intelligence profile.
#[derive(Clone)]
pub(crate) struct CoreCandidate<'a> {
    /// Its identity in decision records.
    pub id: String,
    pub provider: &'a str,
    pub model: &'a str,
    /// The reasoning effort the candidate states (spec 0014 §5.2). It is used
    /// as stated, or the candidate is unsupported on a harness that does not
    /// accept it.
    pub reasoning: &'a str,
    pub approval: Option<&'a aq_profiles::roles::RoutingApproval>,
    pub harnesses: &'a [String],
}
impl<'a> CoreProfile<'a> {
    /// The launch a role snapshot resolved: each candidate states its
    /// reasoning, and the execution profile names one environment and one
    /// credential profile per harness.
    pub fn launch(launch: &'a aq_profiles::roles::Launch<'a>) -> Self {
        Self {
            candidates: (launch.candidates.iter())
                .map(|c| CoreCandidate {
                    id: c.derived_id(),
                    provider: &c.provider,
                    model: &c.model,
                    reasoning: &c.reasoning,
                    approval: c.routing.as_ref(),
                    harnesses: &c.harnesses,
                })
                .collect(),
            harnesses: &launch.execution.harnesses,
            environments: launch.execution.pinned_environments(),
            credentials: &launch.execution.credentials,
            confinement: launch.execution.confinement.execution_confinement(),
        }
    }
}
/// The candidates in deterministic profile order and where they may run.
pub(crate) struct CoreProfile<'a> {
    pub candidates: Vec<CoreCandidate<'a>>,
    pub harnesses: &'a [String],
    pub environments: &'a [String],
    pub credentials: &'a std::collections::BTreeMap<String, String>,
    pub confinement: aq_profiles::ExecutionConfinement,
}
/// A credential profile reference names a profile by `id@version` or by id.
fn names_profile(reference: &str, profile: &aq_session_protocol::ArtifactRef) -> bool {
    reference == profile_key(profile) || reference == profile.id.as_str()
}
pub(crate) struct CoreInstallation<'a> {
    pub harnesses: &'a [InstalledHarness],
    pub observed_at_ms: u64,
    pub expires_at_ms: u64,
}
pub(crate) type CandidateResult = std::result::Result<(), (CandidateState, &'static str)>;
pub(crate) type DeliveryCheck<'a> =
    dyn Fn(&AuthorizedCredential) -> Option<Option<CredentialDelivery>> + 'a;
pub(crate) type CostCheck<'a> =
    dyn Fn(&InstalledHarness, Option<&CandidateEstimate>) -> CandidateResult + 'a;
pub(crate) struct CoreInputs<'a> {
    pub backend_kind: Option<BackendKind>,
    pub target: ObservationTarget,
    pub installation: CoreInstallation<'a>,
    pub credentials: &'a [AuthorizedCredential],
    pub observations: &'a [AvailabilityObservation],
    pub estimates: &'a [CandidateEstimate],
    pub launches: &'a [CoreLaunch<'a>],
    pub ceilings: &'a ResourceCeilings,
    pub allowed_environments: &'a [String],
    pub placement: Option<&'a Placement>,
    pub balancing: Option<&'a BalancingSnapshot>,
    pub route: Option<&'a RouteLimits>,
    pub now_ms: u64,
    pub global: Option<&'static str>,
    pub environment_denied: &'static str,
    pub installation_stale: &'static str,
    pub delivery: &'a DeliveryCheck<'a>,
    pub cost: &'a CostCheck<'a>,
}
pub(crate) struct CoreOutcome {
    pub selected: Option<(ConcreteChoice, u64, usize)>,
    pub traces: Vec<CandidateTrace>,
    pub reason_codes: Vec<String>,
}
pub(crate) fn profile_key(profile: &aq_session_protocol::ArtifactRef) -> String {
    format!("{}@{}", profile.id.as_str(), profile.version.as_str())
}
impl CoreInputs<'_> {
    fn balancing_policy(&self) -> Option<&BalancingPolicy> {
        self.route
            .and_then(|r| r.balancing.as_ref())
            .or_else(|| self.balancing.map(|s| &s.policy))
    }
}
struct Evaluation<'a> {
    profile: &'a CoreProfile<'a>,
    policy: &'a SelectionPolicy,
    input: &'a CoreInputs<'a>,
}
mod ranking;
use ranking::{EvaluatedRow, rank};

pub(crate) fn evaluate(
    profile: &CoreProfile<'_>,
    policy: &SelectionPolicy,
    input: &CoreInputs<'_>,
    unavailable: &std::collections::BTreeMap<String, &'static str>,
) -> Result<CoreOutcome> {
    let context = Evaluation {
        input,
        policy,
        profile,
    };
    let mut rows = Vec::new();
    let mut harnesses: Vec<_> = input.installation.harnesses.iter().collect();
    harnesses.sort_by_key(|h| {
        (
            &h.harness,
            &h.environment.digest,
            &h.adapter.digest,
            &h.cli_version,
        )
    });
    for candidate in &profile.candidates {
        context.candidate_rows(candidate, &harnesses, &mut rows)?;
    }
    rank(rows, input, unavailable)
}

impl Evaluation<'_> {
    fn prepared_harness<'a>(
        &'a self,
        name: &str,
        harness: &'a InstalledHarness,
    ) -> Option<(&'a InstalledHarness, &'a CoreLaunch<'a>)> {
        if harness.harness != name
            || !self
                .profile
                .environments
                .iter()
                .any(|e| names_profile(e, &harness.environment))
        {
            return None;
        }
        let launch =
            self.input.launches.iter().find(|l| {
                l.harness == name && names_profile(l.environment, &harness.environment)
            })?;
        Some((harness, launch))
    }
    fn candidate_rows(
        &self,
        candidate: &CoreCandidate<'_>,
        harnesses: &[&InstalledHarness],
        rows: &mut Vec<EvaluatedRow>,
    ) -> Result<()> {
        let before = rows.len();
        for name in self
            .profile
            .harnesses
            .iter()
            .filter(|name| candidate.harnesses.contains(name))
        {
            let reference = self
                .profile
                .credentials
                .get(name)
                .map_or("unconfigured", String::as_str);
            if !(name == "opencode" && candidate.provider == "ollama")
                && self.input.credentials.iter().any(|c| {
                    names_profile(reference, &c.profile) && c.provider != candidate.provider
                })
            {
                continue;
            }
            // Ollama endpoints belong to the node and do not use the
            // execution profile's (possibly OpenAI) subscription. Select an
            // enabled endpoint with live delivery evidence for this node.
            let (reference, credential) = if name == "opencode" && candidate.provider == "ollama" {
                let endpoint = self
                    .input
                    .credentials
                    .iter()
                    .filter(|c| c.is_ollama_record() && c.enabled && c.provisionable)
                    .filter(|c| matches!((self.input.delivery)(c), Some(Some(_))))
                    .min_by_key(|c| &c.profile.id);
                (
                    endpoint.map_or("unconfigured", |c| c.profile.id.as_str()),
                    endpoint,
                )
            } else {
                (
                    reference,
                    self.input.credentials.iter().find(|c| {
                        names_profile(reference, &c.profile) && c.provider == candidate.provider
                    }),
                )
            };
            for (harness, launch) in harnesses
                .iter()
                .filter_map(|h| self.prepared_harness(name, h))
            {
                ensure(rows.len() < 128, "candidate fanout exceeds published bound")?;
                // Earlier picker entries qualified Ollama tags with "ollama/".
                // Prefer a literally advertised tag, otherwise remove exactly
                // that one legacy prefix before checking and sealing the tag.
                let normalized;
                let candidate = if name == "opencode"
                    && candidate.provider == "ollama"
                    && !harness.ollama_models.iter().any(|m| m == candidate.model)
                    && let Some(model) = candidate.model.strip_prefix("ollama/")
                    && !aq_profiles::roles::magnitude::reserved(model)
                {
                    normalized = CoreCandidate {
                        model,
                        ..candidate.clone()
                    };
                    &normalized
                } else {
                    candidate
                };
                let composition = Composition {
                    candidate,
                    harness,
                    launch,
                    credential,
                };
                rows.push(composition.row(self, reference)?);
            }
        }
        if before == rows.len() {
            ensure(rows.len() < 128, "candidate fanout exceeds published bound")?;
            rows.push(candidate.unavailable()?);
        }
        Ok(())
    }
}

/// An empty approval set is a task-wide wait, independent of the polling
/// worker. Reuse the exact same approval check as per-composition selection.
pub fn has_approved_candidate(
    launch: &aq_profiles::roles::Launch<'_>,
    required: &aq_routing::Qualification,
) -> bool {
    CoreProfile::launch(launch)
        .candidates
        .iter()
        .any(|c| c.qualify(required).is_ok())
}

impl CoreCandidate<'_> {
    // The launch is resolved from this exact level and execution profile.
    // An installed model alone cannot extend its approved scope.
    fn qualify(&self, required: &aq_routing::Qualification) -> CandidateResult {
        let denied = CandidateState::PolicyDenied;
        let Some(approval) = self.approval.filter(|_| self.harnesses.len() == 1) else {
            return Err((denied, "route_approval_missing"));
        };
        if !required.risk.approved_by(&approval.max_risk) {
            return Err((denied, "route_risk_not_approved"));
        }
        if !required
            .capabilities
            .iter()
            .all(|c| approval.capabilities.contains(c))
        {
            return Err((denied, "route_capabilities_not_approved"));
        }
        Ok(())
    }
    fn trace(&self, id: String, harness: &str, environment: String) -> CandidateTrace {
        CandidateTrace {
            balancing: None,
            candidate_id: id,
            profile_candidate_id: self.id.clone(),
            provider: self.provider.into(),
            model: self.model.into(),
            harness: harness.into(),
            environment,
            credential_profile: None,
            state: CandidateState::Eligible,
            reason_codes: vec!["candidate_evaluated".into()],
            observation_ids: vec![],
        }
    }
    fn unavailable(&self) -> Result<EvaluatedRow> {
        let id = format!(
            "choice:{}",
            digest(&(&self.id, "no-compatible-composition"))?.as_str()
        );
        let mut trace = self.trace(id, "unavailable", "unavailable".into());
        trace.state = CandidateState::Unsupported;
        trace.reason_codes = vec![if self.provider == "ollama"
            && self.harnesses.iter().any(|h| h == "opencode")
        {
            "node_does_not_advertise_opencode_on_ollama".into()
        } else {
            "compatible_installed_composition_unavailable".into()
        }];
        Ok(EvaluatedRow {
            trace,
            choice: None,
            revision: 0,
        })
    }
}

impl Composition<'_> {
    fn row(&self, context: &Evaluation<'_>, reference: &str) -> Result<EvaluatedRow> {
        let Self {
            candidate,
            harness,
            credential,
            ..
        } = *self;
        let id = format!(
            "choice:{}",
            digest(&(
                candidate.id.as_str(),
                &harness.adapter,
                &harness.environment,
                &harness.cli_version,
                reference
            ))?
            .as_str()
        );
        let mut trace = candidate.trace(id, &harness.harness, profile_key(&harness.environment));
        trace.credential_profile = credential.map(|c| c.profile.clone());
        let choice = match self.check(context, context.input.global, &mut trace) {
            Ok(choice) => choice,
            Err((state, reason)) => {
                trace.state = state;
                trace.reason_codes = vec![reason.into()];
                None
            }
        };
        let revision = credential.map_or(0, |c| c.revision);
        Ok(EvaluatedRow {
            trace,
            choice,
            revision,
        })
    }
}
