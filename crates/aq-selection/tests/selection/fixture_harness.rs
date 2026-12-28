//! The deterministic `fixture` test harness: Claude's docker-local adapter running the
//! template's own CLI. It has no catalog entry, so it needs no bundle, and only a node
//! that declares it is offered it. Catalog harnesses still need their bundle.
use super::*;

const FIXTURE: &str = "fixture";
const CLAUDE_ADAPTER: &str = "aq.claude-result-local-adapter";

/// The common fixture with the fallback candidate (`gemini`) renamed to `fixture`,
/// declared on the node with Claude's catalog adapter and no bundle.
fn fixture_candidate() -> (Fx, SelectionInputs) {
    let (mut fx, mut input) = fixture();
    let rename = |h: &mut String| {
        if h == "gemini" {
            *h = FIXTURE.into()
        }
    };
    fx.intelligence
        .candidates
        .iter_mut()
        .for_each(|c| c.harnesses.iter_mut().for_each(rename));
    fx.execution.harnesses.iter_mut().for_each(rename);
    let profile = fx.execution.credentials.remove("gemini").unwrap();
    fx.execution.credentials.insert(FIXTURE.into(), profile);
    let mut node = installed(FIXTURE);
    node.adapter = artifact(CLAUDE_ADAPTER);
    input.node.harnesses[1] = node;
    input.launches[1] = prepared(FIXTURE);
    // Only the fixture candidate remains.
    fx.intelligence.candidates.remove(0);
    (fx, input)
}
#[test]
fn a_fixture_candidate_runs_without_a_bundle_on_a_node_that_declares_it() {
    let (fx, input) = fixture_candidate();
    assert!(aq_harness_catalog::catalog().harness(FIXTURE).is_none());
    let chosen = select(&fx, &input).unwrap().resolved.unwrap().choice;
    assert_eq!(
        (chosen.harness.as_str(), chosen.model.as_str()),
        (FIXTURE, "model-b")
    );
}

#[test]
fn a_node_that_does_not_declare_the_fixture_is_never_offered_it() {
    let (fx, mut input) = fixture_candidate();
    input.node.harnesses.retain(|h| h.harness != FIXTURE);
    let out = select(&fx, &input).unwrap();
    assert!(out.resolved.is_none(), "{:?}", out.traces);
    // A node declaring only Claude under the same adapter does not stand in for it.
    let mut claude = installed("claude");
    claude.adapter = artifact(CLAUDE_ADAPTER);
    input.node.harnesses.push(claude);
    assert!(select(&fx, &input).unwrap().resolved.is_none());
}

#[test]
fn claude_on_a_node_without_its_bundle_is_refused_as_before() {
    let (mut fx, mut input) = fixture_candidate();
    let rename = |h: &mut String| {
        if h == FIXTURE {
            *h = "claude".into()
        }
    };
    fx.intelligence
        .candidates
        .iter_mut()
        .for_each(|c| c.harnesses.iter_mut().for_each(rename));
    fx.execution.harnesses.iter_mut().for_each(rename);
    let profile = fx.execution.credentials.remove(FIXTURE).unwrap();
    fx.execution.credentials.insert("claude".into(), profile);
    let catalog = aq_harness_catalog::catalog().harness("claude").unwrap();
    let h = &mut input.node.harnesses[1];
    h.harness = "claude".into();
    h.cli_version = catalog.cli_version.clone();
    input.launches[1] = prepared("claude");
    let out = select(&fx, &input).unwrap();
    assert!(out.resolved.is_none());
    assert!(
        out.traces
            .iter()
            .any(|t| t.state == CandidateState::Unsupported
                && t.reason_codes
                    .contains(&"harness_bundle_unavailable".into())),
        "{:?}",
        out.traces
    );
}
