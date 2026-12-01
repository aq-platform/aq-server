//! Both nominal families must retain the published one-hour receipt chain.
use super::*;

#[test]
fn historical_long_contract_matches_the_published_one_hour_schema() {
    let legacy = legacy_long_contract_artifact().unwrap();
    let mut schema = long_schema();
    let prefix = if legacy.id.as_str().contains("registry-refresh") {
        "PreparationRefreshV1PhasePolicy"
    } else {
        "PreparationV2PhasePolicy"
    };
    for definition in [prefix, "DeliveryClock"] {
        let field = if definition == "DeliveryClock" {
            "valid_for_ms"
        } else {
            "maximum_execution_lease_ms"
        };
        schema["$defs"][definition]["properties"][field]["maximum"] = json!(3_600_000);
        schema["$defs"][definition]["properties"][field]["minimum"] = json!(0);
    }
    let manifest = json!({"schema_version":3,"publication":"aq-admission/0.1.11",
        "scope":"explicit-interactive-one-hour",
        "schema_digest":Digest::of(&canonical(&schema)),
        "required_features":required_features()});
    let domain = if legacy.id.as_str().contains("registry-refresh") {
        "aq.phase-refresh.contract.v1"
    } else {
        "aq.phase.contract.v2"
    };
    assert_eq!(
        legacy.digest,
        Digest::of(&canonical(&json!([domain, manifest])))
    );
}

#[test]
fn historical_long_proposal_and_acceptance_keep_their_original_digests() {
    assert_historical_chain(historical_case(true));
}

#[test]
fn historical_docker_local_claude_preparation_keeps_its_original_receipt_chain() {
    assert_historical_chain(historical_case(false));
    let mut current = historical_case(false).proposal;
    current.negotiation.contract = long_contract_artifact().unwrap();
    assert_eq!(
        current.validate().unwrap_err().0,
        "long execution requires explicit interactive Codex or docker-local Claude or Codex manifest",
        "new proposals still require explicit container confinement"
    );
}

fn historical_case(interactive: bool) -> Case {
    let mut c = case();
    c.proposal.policy.schema_version = 3;
    c.proposal.negotiation.contract = legacy_long_contract_artifact().unwrap();
    let offer = &mut c.proposal.original.offered;
    let manifest = &mut offer.offer.manifest;
    let previous_adapter = manifest.harness.adapter.clone();
    manifest.terminal.input_enabled = interactive;
    let (harness, version, adapter_id) = if interactive {
        ("codex", "0.166.0", "aq.codex-result-local-adapter")
    } else {
        // The published one-hour dialect admitted this manifest before the
        // current container-confinement requirement was introduced.
        ("claude", "2.1.318", "aq.claude-result-local-adapter")
    };
    manifest.harness.harness = aq_session_protocol::Text::new(harness).unwrap();
    manifest.harness.cli_version = aq_session_protocol::Text::new(version).unwrap();
    manifest.harness.adapter.id = aq_session_protocol::Text::new(adapter_id).unwrap();
    c.proposal.choice.harness = manifest.harness.clone();
    let mut adapter = offer
        .artifacts
        .iter()
        .find(|r| r.artifact == previous_adapter)
        .unwrap()
        .clone();
    adapter.artifact = manifest.harness.adapter.clone();
    offer.artifacts.push(adapter);
    offer.offer.binding.launch_manifest_digest =
        aq_session_protocol::canonical_digest(manifest).unwrap();
    c
}

fn assert_historical_chain(mut c: Case) {
    c.proposal.validate().unwrap();
    let original = canonical(&c.proposal);
    let digest = c.proposal.digest().unwrap();
    c.accept.negotiation = c.proposal.negotiation.clone();
    c.accept.proposal_digest = digest.clone();
    c.accept.original.acceptance.binding = offer_binding(&c.proposal);
    c.accepted.negotiation = c.accept.negotiation.clone();
    c.accepted.request_digest = c.accept.digest().unwrap();
    c.accepted.lease.binding = offer_binding(&c.proposal);
    c.accepted.lease.materials[0].binding = offer_binding(&c.proposal);
    c.accepted.lease.proposal_digest = digest.clone();
    c.accepted.lease.policy_digest = c.proposal.policy.digest().unwrap();
    c.accepted.lease.choice_digest = c.proposal.choice.digest().unwrap();
    c.accepted.validate_for(&c.accept, &c.proposal).unwrap();
    assert_eq!(canonical(&c.proposal), original);
    assert_eq!(c.proposal.digest().unwrap(), digest);
    assert_ne!(
        c.proposal.negotiation.contract,
        long_contract_artifact().unwrap()
    );

    // Compatibility is exact and retains the old policy's ceiling.
    let mut invalid = c.proposal.clone();
    invalid.policy.maximum_execution_lease_ms = 3_600_001;
    assert_eq!(
        invalid.validate().unwrap_err().0,
        "historical interactive one-hour policy/manifest"
    );
    invalid = c.proposal.clone();
    invalid.negotiation.contract.digest = Digest::of(b"unknown historical schema");
    assert_eq!(
        invalid.validate().unwrap_err().0,
        "unsupported exact phase contract"
    );
    invalid = c.proposal;
    invalid.policy.schema_version = 2;
    assert_eq!(
        invalid.validate().unwrap_err().0,
        "exact phase policy contract selection"
    );
}

fn offer_binding(proposal: &Proposal) -> aq_admission::LaunchBinding {
    proposal.original.offered.offer.binding.clone()
}
