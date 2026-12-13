//! Current long-return eligibility is separate from immutable receipt validity.
use aq_session_protocol::LaunchManifest;
use serde::Serialize;

pub const RETURN_HARNESS_INELIGIBLE: &str = "return_harness_ineligible";

#[derive(Debug, Serialize)]
pub struct ReturnHarnessRefusal {
    pub code: &'static str,
    pub harness: String,
    pub version: String,
    pub adapter: String,
    pub accepted_requirement: String,
}
impl ReturnHarnessRefusal {
    pub fn detail(&self) -> String {
        format!(
            "Long return is not available for {} {} ({}); requires {}. Replacement follows normal retry and custody rules.",
            self.harness, self.version, self.adapter, self.accepted_requirement
        )
    }
}

pub fn long_return_refusal(manifest: &LaunchManifest) -> Option<ReturnHarnessRefusal> {
    let policy = crate::preparation_v2::PhasePolicy {
        schema_version: 3,
        maximum_preparation_ms: 1,
        maximum_execution_lease_ms: 1,
        maximum_observation_ms: 1,
    };
    if policy.validate_for_manifest(manifest).is_ok() {
        return None;
    }
    let harness = manifest.harness.harness.as_str();
    let accepted_requirement = if manifest.terminal.input_enabled && harness == "codex" {
        format!(
            "interactive Codex {} with aq.codex-result-local-adapter",
            aq_harness_catalog::CODEX_CLI_VERSION
        )
    } else if let Some(profile) = crate::DOCKER_LOCAL_PROFILES
        .iter()
        .find(|p| p.harness == harness)
    {
        format!(
            "docker-local {} {} with {}, container confinement and disabled terminal input",
            profile.harness, profile.cli_version, profile.adapter
        )
    } else {
        format!(
            "interactive Codex {} or a catalog docker-local harness manifest",
            aq_harness_catalog::CODEX_CLI_VERSION
        )
    };
    Some(ReturnHarnessRefusal {
        code: RETURN_HARNESS_INELIGIBLE,
        harness: harness.into(),
        version: manifest.harness.cli_version.as_str().into(),
        adapter: manifest.harness.adapter.id.as_str().into(),
        accepted_requirement,
    })
}
