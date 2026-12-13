use aq_playbooks_model::*;
use aq_playbooks_runner::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub const A: &str = "project:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
pub const B: &str = "project:22222222-2222-4222-8222-222222222222";

pub fn contract() -> EventContract {
    EventContract {
        name: "fixture.ready".into(),
        version: "1".into(),
        payload: Schema::Null,
        trusted_producers: BTreeSet::from(["fixture".into()]),
        scopes: BTreeSet::from(["project".into(), PROJECT_SCOPE_PATTERN.into()]),
        correlation_fields: BTreeSet::new(),
        subject_field: None,
        revision_field: None,
        max_payload_bytes: 1024,
        retention_ms: 1000,
        sensitive_payload_fields: BTreeSet::new(),
    }
}

pub fn content(scope: &str) -> ArtifactContent {
    let event = contract();
    ArtifactContent {
        format_version: FORMAT_VERSION,
        compiler: "scope-test".into(),
        source: SourceBinding {
            digest: hash_bytes(b"scope-test"),
            header: SourceHeader {
                format_version: FORMAT_VERSION,
                id: "scope-test".into(),
                scope: scope.into(),
                interfaces: BTreeSet::from(["main".into()]),
                definitions: BTreeSet::new(),
            },
        },
        playbook: Playbook {
            id: "scope-test".into(),
            scope: scope.into(),
            purpose: "Exact scope routing".into(),
            entries: BTreeMap::from([(
                "main".into(),
                EntryPoint {
                    input: Schema::Null,
                    outcomes: BTreeMap::from([("ok".into(), Schema::Null)]),
                    start: "return".into(),
                },
            )]),
            steps: BTreeMap::from([(
                "return".into(),
                Step {
                    op: Operation::Return {
                        outcome: "ok".into(),
                        output: Expr::literal(Value::Null),
                    },
                    edges: BTreeMap::new(),
                    on_error: None,
                },
            )]),
            triggers: vec![Trigger {
                id: "ready".into(),
                event: ContractRef {
                    name: event.name.clone(),
                    fingerprint: event.fingerprint().unwrap(),
                },
                entry: "main".into(),
                input: Expr::literal(Value::Null),
            }],
            limits: Limits::default(),
            required_capabilities: BTreeSet::new(),
        },
        registry: Registry {
            commands: BTreeMap::new(),
            events: BTreeMap::from([(event.name.clone(), event)]),
        },
        dependencies: BTreeMap::new(),
        definitions: BTreeMap::new(),
        source_map: BTreeMap::new(),
    }
}

pub fn envelope(scope: &str, id: &str) -> EventEnvelope {
    let event = contract();
    EventEnvelope {
        producer: "fixture".into(),
        event_id: id.into(),
        contract: ContractRef {
            name: event.name.clone(),
            fingerprint: event.fingerprint().unwrap(),
        },
        scope: scope.into(),
        correlation: BTreeMap::new(),
        subject: None,
        revision: None,
        causation: None,
        occurred_at_ms: None,
        observed_at_ms: None,
        payload: Value::Null,
    }
}

/// Identical scenario for both storage implementations, using logical time only.
pub fn scenario(store: impl Storage, namespace: &str) -> Value {
    let engine = Engine::new(store, namespace, "scope-test").unwrap();
    for (binding, scope) in [("a1", A), ("a2", A), ("b", B), ("legacy", "project")] {
        let artifact = Artifact::seal(content(scope)).unwrap();
        let digest = artifact.digest.clone();
        engine.install(artifact).unwrap();
        engine
            .activate(
                binding,
                &digest,
                Authority {
                    actor: binding.into(),
                    scope: scope.into(),
                    capabilities: BTreeSet::new(),
                },
            )
            .unwrap();
    }
    // Release and reopen to exercise persisted activations and trigger indexes.
    engine.release().unwrap();
    let engine = Engine::new(engine.store, namespace, "scope-reopened").unwrap();
    let mut summary = vec![];
    for (id, scope, expected) in [
        ("a", A, vec!["a1", "a2"]),
        ("b", B, vec!["b"]),
        ("legacy", "project", vec!["legacy"]),
        (
            "uppercase",
            "project:AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA",
            vec![],
        ),
    ] {
        let event = envelope(scope, id);
        let accepted = engine.admit_event("fixture", event.clone(), 1).unwrap();
        assert_eq!(accepted.destinations, expected.len());
        assert!(engine.admit_event("fixture", event, 1).unwrap().duplicate);
        assert_eq!(engine.fanout(&accepted.key, 10, 1).unwrap(), expected.len());
        assert_eq!(engine.fanout(&accepted.key, 10, 1).unwrap(), 0);
        let snapshot = engine.snapshot().unwrap();
        let mut actors: Vec<_> = snapshot.events[&accepted.key]
            .destinations
            .iter()
            .map(|d| {
                let run = &snapshot.runs[d.run.as_ref().unwrap()];
                assert_eq!(run.authority.scope, scope);
                run.authority.actor.clone()
            })
            .collect();
        actors.sort();
        assert_eq!(actors, expected);
        summary.push(json!({"scope":scope,"actors":actors}));
    }
    let digest = engine.snapshot().unwrap().bindings["a1"].artifact.clone();
    for malformed in ["project:", "project:bad", PROJECT_SCOPE_PATTERN] {
        let error = engine
            .activate(
                "bad",
                &digest,
                Authority {
                    actor: "bad".into(),
                    scope: malformed.into(),
                    capabilities: BTreeSet::new(),
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("invalid_scope"), "{error}");
        let error = engine
            .admit_event("fixture", envelope(malformed, malformed), 1)
            .unwrap_err();
        assert!(error.to_string().contains("invalid_scope"), "{error}");
        let issues = content(malformed).validate_structure();
        assert!(issues.iter().any(|i| i.code == "invalid_scope"));
    }
    engine.release().unwrap();
    json!(summary)
}
