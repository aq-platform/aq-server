//! The long (schema 3) phase admits docker-local manifests with container
//! confinement and terminal input disabled.

use aq_admission::preparation_v2::PhasePolicy;
use aq_session_protocol::{Capability, LaunchManifest, Text};

fn manifest() -> LaunchManifest {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../artifacts/preparation-v2.fixture.json")).unwrap();
    serde_json::from_value(fixture["proposal"]["original"]["offered"]["offer"]["manifest"].clone())
        .unwrap()
}
fn long() -> PhasePolicy {
    PhasePolicy {
        schema_version: 3,
        maximum_preparation_ms: 30000,
        maximum_execution_lease_ms: 900000,
        maximum_observation_ms: 2000,
    }
}
fn claude(capabilities: &[&str]) -> LaunchManifest {
    let mut m = manifest();
    m.harness.harness = Text::new("claude").unwrap();
    m.harness.cli_version = Text::new("2.1.318").unwrap();
    m.harness.adapter.id = Text::new("aq.claude-result-local-adapter").unwrap();
    m.terminal.input_enabled = false;
    m.harness.required_capabilities = capabilities
        .iter()
        .map(|id| Capability {
            id: Text::new(*id).unwrap(),
            version: 1,
        })
        .collect();
    m
}

#[test]
fn long_phase_claude_manifest_requires_container_confinement() {
    let container = "aq.harness.container-confinement";
    let native = "aq.harness.confined-worktree";
    let base = ["aq.harness.startup-context", "aq.harness.stop"];
    let with = |extra: &[&str]| claude(&[&base[..], extra].concat());
    assert!(long().validate_for_manifest(&with(&[container])).is_ok());
    assert!(
        long().validate_for_manifest(&with(&[])).is_err(),
        "no confinement"
    );
    assert!(
        long().validate_for_manifest(&with(&[native])).is_err(),
        "native"
    );
    assert!(
        long()
            .validate_for_manifest(&with(&[container, native]))
            .is_err(),
        "both"
    );
    let mut input = with(&[container]);
    input.terminal.input_enabled = true;
    assert!(
        long().validate_for_manifest(&input).is_err(),
        "terminal input"
    );
    let mut other = with(&[container]);
    other.harness.cli_version = Text::new("2.1.319").unwrap();
    assert!(long().validate_for_manifest(&other).is_err(), "other CLI");
}

fn codex_sandbox(capabilities: &[&str]) -> LaunchManifest {
    let mut m = claude(capabilities);
    m.harness.harness = Text::new("codex").unwrap();
    m.harness.cli_version = Text::new(aq_harness_catalog::CODEX_CLI_VERSION).unwrap();
    m.harness.adapter.id = Text::new("aq.codex-docker-result-local-adapter").unwrap();
    m
}

#[test]
fn long_phase_docker_local_codex_manifest_requires_exact_adapter_and_container_confinement() {
    let container = "aq.harness.container-confinement";
    let native = "aq.harness.confined-worktree";
    let base = ["aq.harness.startup-context", "aq.harness.stop"];
    let with = |extra: &[&str]| codex_sandbox(&[&base[..], extra].concat());
    assert!(long().validate_for_manifest(&with(&[container])).is_ok());
    assert!(long().validate_for_manifest(&with(&[])).is_err(), "none");
    assert!(
        long().validate_for_manifest(&with(&[native])).is_err(),
        "native"
    );
    assert!(
        long()
            .validate_for_manifest(&with(&[container, native]))
            .is_err(),
        "both"
    );
    let mut input = with(&[container]);
    input.terminal.input_enabled = true;
    assert!(
        long().validate_for_manifest(&input).is_err(),
        "terminal input"
    );
    let mut other = with(&[container]);
    other.harness.cli_version = Text::new("0.167.0").unwrap();
    assert!(long().validate_for_manifest(&other).is_err(), "other CLI");
    // The adapter identity is exact: neither the interactive Codex adapter
    // nor the Claude adapter admits a container-confined Codex manifest,
    // and the Codex docker adapter does not admit Claude.
    for adapter in [
        "aq.codex-result-local-adapter",
        "aq.claude-result-local-adapter",
        "aq.codex-docker-result-local-adapter-x",
    ] {
        let mut wrong = with(&[container]);
        wrong.harness.adapter.id = Text::new(adapter).unwrap();
        assert!(long().validate_for_manifest(&wrong).is_err(), "{adapter}");
    }
    let mut claude_harness = with(&[container]);
    claude_harness.harness.harness = Text::new("claude").unwrap();
    assert!(
        long().validate_for_manifest(&claude_harness).is_err(),
        "claude harness"
    );
    // The Claude path is unchanged.
    assert!(
        long()
            .validate_for_manifest(&claude(&[&base[..], &[container]].concat()))
            .is_ok()
    );
}

#[test]
fn long_phase_opencode_manifest_requires_container_confinement_without_terminal_input() {
    let mut manifest = claude(&[aq_session_protocol::CONTAINER_CONFINEMENT_CAPABILITY]);
    manifest.harness.harness = Text::new("opencode").unwrap();
    manifest.harness.cli_version = Text::new("1.18.35").unwrap();
    manifest.harness.adapter.id = Text::new("aq.opencode-result-local-adapter").unwrap();
    assert!(long().validate_for_manifest(&manifest).is_ok());

    manifest.terminal.input_enabled = true;
    assert!(long().validate_for_manifest(&manifest).is_err());
    manifest.terminal.input_enabled = false;
    manifest.harness.required_capabilities[0].id =
        Text::new(aq_session_protocol::NATIVE_CONFINEMENT_CAPABILITY).unwrap();
    assert!(long().validate_for_manifest(&manifest).is_err());
}

#[test]
fn codex_rollout_accepts_both_versions_and_refuses_unlisted_versions() {
    for interactive in [false, true] {
        let mut m = codex_sandbox(&["aq.harness.container-confinement"]);
        m.terminal.input_enabled = interactive;
        if interactive {
            m.harness.adapter.id = Text::new("aq.codex-result-local-adapter").unwrap();
        }
        for version in ["0.166.0", "0.177.3"] {
            m.harness.cli_version = Text::new(version).unwrap();
            long().validate_for_manifest(&m).unwrap();
            aq_admission::preparation_refresh_v1::PhasePolicy {
                schema_version: 3,
                maximum_preparation_ms: 30000,
                maximum_execution_lease_ms: 900000,
                maximum_observation_ms: 2000,
            }
            .validate_for_manifest(&m)
            .unwrap();
        }
        m.harness.cli_version = Text::new("0.177.4").unwrap();
        assert_eq!(
            aq_admission::preparation_refresh_v1::PhasePolicy {
                schema_version: 3,
                maximum_preparation_ms: 30000,
                maximum_execution_lease_ms: 900000,
                maximum_observation_ms: 2000,
            }
            .validate_for_manifest(&m)
            .unwrap_err()
            .0,
            "long execution requires explicit interactive Codex or docker-local Claude or Codex manifest"
        );
        assert_eq!(
            long().validate_for_manifest(&m).unwrap_err().0,
            "long execution requires explicit interactive Codex or docker-local Claude or Codex manifest"
        );
    }
}

#[test]
fn published_rollout_policy_uses_the_pinned_catalog_version() {
    let mut m = codex_sandbox(&[]);
    m.terminal.input_enabled = true;
    m.harness.adapter.id = Text::new("aq.codex-result-local-adapter").unwrap();
    m.harness.cli_version = Text::new("0.177.3").unwrap();
    let policy = aq_admission_rollout::preparation_v2::PhasePolicy {
        schema_version: 3,
        maximum_preparation_ms: 30000,
        maximum_execution_lease_ms: 900000,
        maximum_observation_ms: 2000,
    };
    policy.validate_for_manifest(&m).unwrap();
    m.harness.cli_version = Text::new("0.177.4").unwrap();
    assert_eq!(
        policy.validate_for_manifest(&m).unwrap_err().0,
        "long execution requires explicit interactive Codex manifest"
    );
}
