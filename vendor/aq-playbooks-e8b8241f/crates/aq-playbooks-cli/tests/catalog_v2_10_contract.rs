#![cfg(feature = "scoped_playbooks")]
use aq_playbooks_cli::catalog;
use aq_playbooks_compiler::{CompileInput, Proposal, compile, docs};
use aq_playbooks_model::*;
use serde_json::Value;
#[allow(dead_code)]
#[path = "../../aq-playbooks-runner/tests/fixtures/scoped_playbooks.rs"]
mod scoped;

#[test]
fn scoped_catalog_is_versioned_and_pinned() {
    let old: Registry = serde_json::from_str(include_str!(
        "../../../contracts/aq-host-2.9.0/registry.json"
    ))
    .unwrap();
    let mut expected = old;
    for c in expected.commands.values_mut() {
        c.version = "2.10.0".into();
        c.scopes.insert(PROJECT_SCOPE_PATTERN.into());
    }
    for e in expected.events.values_mut() {
        e.version = "2.10.0".into();
        e.scopes.insert(PROJECT_SCOPE_PATTERN.into());
    }
    assert_eq!(expected, catalog::catalog_v2_10());
    let manifest: Value = serde_json::from_str(catalog::MANIFEST_2_10_JSON).unwrap();
    assert_eq!(
        manifest["fingerprint"],
        digest(&(catalog::VERSION_2_10, &expected)).unwrap()
    );
    for (kind, contracts) in [
        (
            "commands",
            serde_json::to_value(&expected.commands).unwrap(),
        ),
        ("events", serde_json::to_value(&expected.events).unwrap()),
    ] {
        for (name, contract) in contracts.as_object().unwrap() {
            let note = docs::published_notes(kind, name, contract).unwrap();
            assert!(
                note["notes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|n| n.as_str().unwrap().contains("project:<uuid>"))
            );
        }
    }
}

#[test]
fn compiler_accepts_project_scope_and_names_malformed_scope_errors() {
    for scope in ["project", scoped::A, scoped::B, "project:", "project:bad"] {
        let content = scoped::content(scope);
        let input = CompileInput {
            source: format!(
                "---aq-playbook\n{}\n---\nScope test\n",
                serde_json::to_string(&content.source.header).unwrap()
            ),
            proposal: Proposal {
                playbook: content.playbook,
                source_map: content.source_map,
            },
            registry: content.registry,
            dependencies: content.dependencies,
            definitions: content.definitions,
            compiler: "scope-test".into(),
        };
        let result = compile(&input);
        if ["project:", "project:bad"].contains(&scope) {
            assert!(
                result
                    .unwrap_err()
                    .iter()
                    .any(|d| d.code == "invalid_scope")
            );
        } else {
            assert_eq!(result.unwrap().content.playbook.scope, scope);
        }
    }
}

#[test]
fn concrete_contract_scopes_are_exact_and_invalid_registrations_are_named() {
    let mut content = scoped::content(scoped::A);
    let event = content.registry.events.get_mut("fixture.ready").unwrap();
    event.scopes = std::collections::BTreeSet::from([scoped::A.into()]);
    let contract = ContractRef {
        name: event.name.clone(),
        fingerprint: event.fingerprint().unwrap(),
    };
    for (scope, valid) in [(scoped::A, true), (scoped::B, false), ("project", false)] {
        let mut event = scoped::envelope(scope, "exact");
        event.contract = contract.clone();
        assert_eq!(validate_event(&event, &content.registry).is_ok(), valid);
    }
    for scope in ["project:", "project:bad"] {
        assert!(matches!(
            validate_event(&scoped::envelope(scope, "invalid"), &content.registry),
            Err(ModelError::InvalidScope(_))
        ));
        content
            .registry
            .events
            .get_mut("fixture.ready")
            .unwrap()
            .scopes = std::collections::BTreeSet::from([scope.into()]);
        assert!(
            content
                .validate_structure()
                .iter()
                .any(|issue| issue.code == "invalid_scope")
        );
    }
}
