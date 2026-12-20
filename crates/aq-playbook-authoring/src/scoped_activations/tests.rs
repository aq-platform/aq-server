use super::*;
use crate::model::*;
use aq_playbook_host::{
    DomainHost, HostMode, Owner, ProjectActivation, Request,
    runner::{Authority, DispatchResult, Host, Intent, MemoryStorage, Storage},
};
use serde_json::Value;
use std::time::Duration;

const NS: &str = "project-assignments";
struct NoCommands;
impl Host for NoCommands {
    fn authorize(&self, _: &Authority, _: &CommandContract) -> bool {
        false
    }
    fn dispatch(&mut self, _: &Intent) -> DispatchResult {
        panic!("fixture has no commands")
    }
    fn reconcile(&mut self, _: &Intent) -> DispatchResult {
        panic!("fixture has no commands")
    }
}
impl DomainHost for NoCommands {
    fn set_mode(&mut self, _: HostMode) {}
}

fn ready() -> EventContract {
    EventContract {
        name: "aq.work.result_ready".into(),
        version: "fixture".into(),
        payload: Schema::Null,
        trusted_producers: BTreeSet::from(["fixture".into()]),
        scopes: BTreeSet::from(["project".into()]),
        correlation_fields: BTreeSet::new(),
        subject_field: None,
        revision_field: None,
        max_payload_bytes: 1024,
        retention_ms: 1000,
        sensitive_payload_fields: BTreeSet::new(),
    }
}

fn artifact(name: &str, outcome: &str) -> Artifact {
    let event = ready();
    let content = ArtifactContent {
        format_version: FORMAT_VERSION,
        compiler: "project activation fixture".into(),
        source: SourceBinding {
            digest: hash_bytes(outcome.as_bytes()),
            header: SourceHeader {
                format_version: FORMAT_VERSION,
                id: name.into(),
                scope: "project".into(),
                interfaces: BTreeSet::from(["main".into()]),
                definitions: BTreeSet::new(),
            },
        },
        playbook: Playbook {
            id: name.into(),
            scope: "project".into(),
            purpose: "Test exact project assignments".into(),
            entries: BTreeMap::from([(
                "main".into(),
                EntryPoint {
                    input: Schema::Null,
                    outcomes: BTreeMap::from([(outcome.into(), Schema::Null)]),
                    start: "return".into(),
                },
            )]),
            steps: BTreeMap::from([(
                "return".into(),
                Step {
                    op: Operation::Return {
                        outcome: outcome.into(),
                        output: Expr::literal(Value::Null),
                    },
                    edges: BTreeMap::new(),
                    on_error: None,
                },
            )]),
            triggers: vec![Trigger {
                id: "result".into(),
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
    };
    let artifact = Artifact::seal(content).unwrap();
    artifact.verify().unwrap();
    artifact
}

fn catalog(artifacts: &[Artifact]) -> Catalog {
    Catalog {
        artifacts: artifacts
            .iter()
            .map(|a| (a.digest.clone(), a.clone()))
            .collect(),
        active: artifacts
            .iter()
            .map(|a| (a.content.playbook.id.clone(), a.digest.clone()))
            .collect(),
    }
}

async fn call(owner: &Owner, request: Request) -> Value {
    owner.call(request, Duration::from_secs(30)).await.unwrap()
}

async fn owner() -> (Owner, MemoryStorage) {
    let store = MemoryStorage::retaining_settled();
    let saved = store.clone();
    let registry = artifact("delivery", "done").content.registry;
    let owner = Owner::start_registered(
        aq_playbook_host::Registration::new(NS.into(), Default::default(), registry),
        move || Ok(saved),
        |_| Ok(NoCommands),
    )
    .await
    .unwrap();
    (owner, store)
}

async fn reconcile(owner: &Owner, catalog: &Catalog, assignments: &[(Uuid, &Artifact)]) {
    let mut artifacts = BTreeMap::new();
    let mut activations = BTreeMap::new();
    for (project, original) in assignments {
        let derived = catalog.specialize(*project, &original.digest).unwrap();
        let selected = &derived[&original.digest];
        activations.insert(
            selected.content.playbook.id.clone(),
            ProjectActivation {
                artifact: selected.digest.clone(),
                authority: Authority {
                    actor: original.content.playbook.id.clone(),
                    scope: scope(*project),
                    capabilities: BTreeSet::new(),
                },
            },
        );
        for artifact in derived.into_values() {
            artifacts.insert(artifact.digest.clone(), artifact);
        }
    }
    call(
        owner,
        Request::ReconcileProjects {
            artifacts: artifacts.into_values().collect(),
            activations,
            legacy: vec![],
            now_ms: 1,
        },
    )
    .await;
}

async fn result(owner: &Owner, project: Uuid, id: &str) -> String {
    let contract = ready();
    let event = EventEnvelope {
        producer: "fixture".into(),
        event_id: id.into(),
        contract: ContractRef {
            name: contract.name.clone(),
            fingerprint: contract.fingerprint().unwrap(),
        },
        scope: scope(project),
        correlation: BTreeMap::new(),
        subject: None,
        revision: None,
        causation: None,
        occurred_at_ms: None,
        observed_at_ms: None,
        payload: Value::Null,
    };
    let receipt = call(
        owner,
        Request::Event {
            authenticated_producer: "fixture".into(),
            epoch: 0,
            event: Box::new(event),
            requested_at_ms: None,
            now_ms: 1,
        },
    )
    .await;
    assert_eq!(receipt["destinations"], 1, "{receipt}");
    let key = receipt["key"].as_str().unwrap().to_string();
    call(
        owner,
        Request::Fanout {
            event_key: key.clone(),
            limit: 64,
            now_ms: 1,
        },
    )
    .await;
    let status = call(owner, Request::EventStatus { event_key: key }).await;
    status["runs"][0].as_str().unwrap().to_string()
}

#[tokio::test]
async fn two_projects_receive_only_their_assigned_delivery_playbook() {
    let (owner, store) = owner().await;
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let (first, second, unused) = (
        artifact("delivery-a", "a"),
        artifact("delivery-b", "b"),
        artifact("unused", "unused"),
    );
    let catalog = catalog(&[first.clone(), second.clone(), unused]);
    reconcile(&owner, &catalog, &[(a, &first), (b, &second)]).await;
    let a_run = result(&owner, a, "a-result").await;
    let b_run = result(&owner, b, "b-result").await;
    let state = store.load(NS).unwrap().state;
    assert_eq!(state.bindings.len(), 2);
    assert_eq!(state.runs[&a_run].authority.actor, "delivery-a");
    assert_eq!(state.runs[&b_run].authority.actor, "delivery-b");
    call(&owner, Request::Tick { now_ms: 2 }).await;
    assert_eq!(
        store.settled_run(NS, &a_run).unwrap().outcome.as_deref(),
        Some("a")
    );
    assert_eq!(
        store.settled_run(NS, &b_run).unwrap().outcome.as_deref(),
        Some("b")
    );
    call(&owner, Request::Stop).await;
}

#[tokio::test]
async fn reassignment_preserves_admitted_delivery_and_changes_next_result() {
    let (owner, store) = owner().await;
    let project = Uuid::from_u128(1);
    let mut old = artifact("old", "old").content;
    old.playbook.entries.get_mut("main").unwrap().start = "wait".into();
    old.playbook.steps.insert(
        "wait".into(),
        Step {
            op: Operation::Wait {
                event: None,
                correlation: BTreeMap::new(),
                minimum_revision: None,
                deadline_ms: 10,
                bind: "clock".into(),
            },
            edges: BTreeMap::from([("timeout".into(), "return".into())]),
            on_error: Some("return".into()),
        },
    );
    let (old, new) = (Artifact::seal(old).unwrap(), artifact("new", "new"));
    let catalog = catalog(&[old.clone(), new.clone()]);
    reconcile(&owner, &catalog, &[(project, &old)]).await;
    let old_run = result(&owner, project, "old-result").await;
    call(&owner, Request::Tick { now_ms: 1 }).await;
    assert_eq!(
        store.load(NS).unwrap().state.runs[&old_run].status,
        aq_playbook_host::runner::RunStatus::Waiting
    );
    let old_digest = store.load(NS).unwrap().state.runs[&old_run]
        .artifact
        .clone();
    reconcile(&owner, &catalog, &[(project, &new)]).await;
    assert_eq!(
        store.load(NS).unwrap().state.runs[&old_run].artifact,
        old_digest
    );
    let new_run = result(&owner, project, "new-result").await;
    call(&owner, Request::Tick { now_ms: 12 }).await;
    assert_eq!(
        store.settled_run(NS, &old_run).unwrap().outcome.as_deref(),
        Some("old")
    );
    assert_eq!(
        store.settled_run(NS, &new_run).unwrap().outcome.as_deref(),
        Some("new")
    );
    assert_eq!(store.load(NS).unwrap().state.bindings.len(), 1);
    call(&owner, Request::Stop).await;
}

#[tokio::test]
async fn saved_artifact_reactivates_every_assignment_and_unchanged_catalog_is_a_noop() {
    let (owner, store) = owner().await;
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let old = artifact("shared", "old");
    let mut catalog = catalog(std::slice::from_ref(&old));
    reconcile(&owner, &catalog, &[(a, &old), (b, &old)]).await;
    let before = store.load(NS).unwrap().state.catalog_revision;
    // A compile waiting for an answer has not changed the saved catalog.
    reconcile(&owner, &catalog, &[(a, &old), (b, &old)]).await;
    assert_eq!(store.load(NS).unwrap().state.catalog_revision, before);
    let saved = artifact("shared", "saved");
    catalog
        .artifacts
        .insert(saved.digest.clone(), saved.clone());
    catalog.active.insert("shared".into(), saved.digest.clone());
    reconcile(&owner, &catalog, &[(a, &saved), (b, &saved)]).await;
    for project in [a, b] {
        let run = result(&owner, project, &project.to_string()).await;
        call(&owner, Request::Tick { now_ms: 2 }).await;
        assert_eq!(
            store.settled_run(NS, &run).unwrap().outcome.as_deref(),
            Some("saved")
        );
    }
    call(&owner, Request::Stop).await;
}

#[test]
fn scoped_authority_requires_exact_project_provenance_and_keeps_legacy() {
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let expected = Authority {
        actor: "source".into(),
        scope: "project".into(),
        capabilities: BTreeSet::new(),
    };
    let mut actual = expected.clone();
    actual.scope = scope(a);
    assert!(authority_matches(&expected, &actual, a));
    assert!(!authority_matches(&expected, &actual, b));
    assert!(authority_matches(&expected, &expected, a));
}

#[tokio::test]
async fn callable_dependency_is_pinned_without_an_unassigned_event_activation() {
    let (owner, store) = owner().await;
    let project = Uuid::from_u128(1);
    let child = artifact("callable", "child");
    let mut parent = artifact("parent", "parent").content;
    parent.dependencies.insert(
        "child".into(),
        CallableDependency {
            binding: child.content.playbook.id.clone(),
            selection: DependencySelection::Catalog {
                allowed_artifacts: BTreeSet::new(),
            },
            artifact: child.digest.clone(),
            interfaces: child.content.playbook.entries.clone(),
            capabilities: BTreeSet::new(),
            scope: "project".into(),
            dependencies: BTreeSet::new(),
        },
    );
    parent.playbook.entries.get_mut("main").unwrap().start = "call".into();
    parent.playbook.steps.insert(
        "call".into(),
        Step {
            op: Operation::Call {
                dependency: "child".into(),
                entry: "main".into(),
                input: Expr::literal(Value::Null),
                mode: CallMode::Wait,
                bind: "child".into(),
            },
            edges: BTreeMap::from([("child".into(), "return".into())]),
            on_error: Some("return".into()),
        },
    );
    let parent = Artifact::seal(parent).unwrap();
    parent.verify().unwrap();
    let catalog = catalog(&[parent.clone(), child.clone()]);
    reconcile(&owner, &catalog, &[(project, &parent)]).await;
    assert_eq!(store.load(NS).unwrap().state.bindings.len(), 1);
    let run = result(&owner, project, "parent-result").await;
    let manifest = store.load(NS).unwrap().state.runs[&run]
        .dependencies
        .clone();
    assert_eq!(manifest.len(), 1);
    // The callable remains installed but cannot receive this project's events.
    call(&owner, Request::Tick { now_ms: 2 }).await;
    call(&owner, Request::Tick { now_ms: 3 }).await;
    assert_eq!(
        store.settled_run(NS, &run).unwrap().outcome.as_deref(),
        Some("parent")
    );
    let children: Vec<_> = store
        .settled_cohorts(NS)
        .into_iter()
        .flat_map(|cohort| cohort.runs)
        .filter(|child| child.parent.as_deref() == Some(&run))
        .collect();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].outcome.as_deref(), Some("child"));
    call(&owner, Request::Stop).await;
}

#[tokio::test]
async fn invalid_assignment_batch_leaves_the_previous_catalog_untouched() {
    let (owner, store) = owner().await;
    let project = Uuid::from_u128(1);
    let original = artifact("delivery", "done");
    let catalog = catalog(std::slice::from_ref(&original));
    reconcile(&owner, &catalog, &[(project, &original)]).await;
    let before = store.load(NS).unwrap().state.catalog_revision;
    let derived = catalog.specialize(project, &original.digest).unwrap();
    let selected = &derived[&original.digest];
    let refused = owner
        .call(
            Request::ReconcileProjects {
                artifacts: derived.values().cloned().collect(),
                activations: BTreeMap::from([(
                    selected.content.playbook.id.clone(),
                    ProjectActivation {
                        artifact: selected.digest.clone(),
                        authority: Authority {
                            actor: "wrong-project".into(),
                            scope: scope(Uuid::from_u128(2)),
                            capabilities: BTreeSet::new(),
                        },
                    },
                )]),
                legacy: vec![],
                now_ms: 2,
            },
            Duration::from_secs(30),
        )
        .await;
    assert!(refused.is_err());
    assert_eq!(store.load(NS).unwrap().state.catalog_revision, before);
    assert_eq!(store.load(NS).unwrap().state.bindings.len(), 1);
    call(&owner, Request::Stop).await;
}

#[test]
fn specialization_preserves_installed_host_contracts() {
    let registry: Registry = serde_json::from_str(include_str!(
        "../../../../vendor/aq-host-catalog-2.3.0/registry.json"
    ))
    .unwrap();
    let read = &registry.commands["work.read"];
    let mut content = artifact("delivery", "done").content;
    content.playbook.triggers.clear();
    content.playbook.entries.get_mut("main").unwrap().input = read.input.clone();
    content.playbook.entries.get_mut("main").unwrap().start = "read".into();
    content.playbook.required_capabilities = read.capabilities.clone();
    content.playbook.steps.insert(
        "read".into(),
        Step {
            op: Operation::Invoke {
                command: ContractRef {
                    name: read.name.clone(),
                    fingerprint: read.fingerprint().unwrap(),
                },
                input: Expr::reference("input"),
                bind: "read".into(),
                retry: None,
            },
            edges: read
                .outcomes
                .keys()
                .map(|name| (name.clone(), "return".into()))
                .collect(),
            on_error: Some("return".into()),
        },
    );
    content.registry = Registry {
        commands: BTreeMap::from([(read.name.clone(), read.clone())]),
        events: BTreeMap::new(),
    };
    let original = Artifact::seal(content).unwrap();
    original.verify().unwrap();
    let catalog = catalog(std::slice::from_ref(&original));
    let derived = catalog
        .specialize(Uuid::from_u128(1), &original.digest)
        .unwrap();
    assert_eq!(
        required(Uuid::from_u128(1), &derived).unwrap(),
        read.capabilities
    );
    assert!(required(Uuid::from_u128(2), &derived).is_err());
    assert!(required(Uuid::from_u128(1), &BTreeMap::new()).is_err());
    let scoped = &derived[&original.digest];
    for command in scoped.content.registry.commands.values() {
        assert!(
            aq_playbook_host::accepts_command(&registry, command),
            "{}",
            command.name
        );
    }
    for event in scoped.content.registry.events.values() {
        assert!(
            aq_playbook_host::accepts_event(&registry, event),
            "{}",
            event.name
        );
    }
    assert_eq!(scoped.content.playbook.scope, scope(Uuid::from_u128(1)));
    assert_eq!(scoped.content.source.digest, original.content.source.digest);
}

#[tokio::test]
async fn manual_admission_of_unassigned_triggered_book_never_publishes_a_binding() {
    let (owner, store) = owner().await;
    let project = Uuid::from_u128(42);
    let assigned = artifact("event-target", "automatic");
    let manual = artifact("by-hand", "manual");
    let catalog = catalog(&[assigned.clone(), manual.clone()]);
    reconcile(&owner, &catalog, &[(project, &assigned)]).await;
    let before = store.load(NS).unwrap().state;
    let derived = catalog.specialize(project, &manual.digest).unwrap();
    let selected = &derived[&manual.digest];
    let request = |entry: &str| Request::AdmitScoped {
        request: Box::new(aq_playbook_host::runner::KeyedAdmissionRequest {
            key: format!("operation/manual/{}/project/{project}", selected.digest),
            binding: selected.content.playbook.id.clone(),
            expected_activation_revision: 91,
            entry: entry.into(),
            input: Value::Null,
            authority: Authority {
                actor: "manual".into(),
                scope: scope(project),
                capabilities: BTreeSet::new(),
            },
        }),
        artifacts: derived.values().cloned().collect(),
        now_ms: 1,
    };
    assert!(
        owner
            .call(request("missing"), Duration::from_secs(30))
            .await
            .is_err()
    );
    assert!(
        !store
            .load(NS)
            .unwrap()
            .state
            .artifacts
            .contains_key(&selected.digest)
    );
    let admitted = call(&owner, request("main")).await;
    let replay = call(&owner, request("main")).await;
    assert_eq!(admitted["receipt"], replay["receipt"]);
    assert_eq!(replay["duplicate"], true);
    let id = admitted["receipt"]["run_id"].as_str().unwrap();
    let state = store.load(NS).unwrap().state;
    assert_eq!(state.runs.len(), 1);
    assert_eq!(state.runs[id].artifact, selected.digest);
    assert_eq!(state.catalog_revision, before.catalog_revision);
    assert_eq!(state.bindings.len(), 1);
    assert!(!state.bindings.contains_key(&selected.content.playbook.id));
    // Both books declare this event. Only the assigned book can start.
    let event = result(&owner, project, "after-manual-start").await;
    assert_eq!(
        store.load(NS).unwrap().state.runs[&event].authority.actor,
        "event-target"
    );
    call(&owner, Request::Tick { now_ms: 2 }).await;
    assert_eq!(
        store.settled_run(NS, id).unwrap().outcome.as_deref(),
        Some("manual")
    );
    call(&owner, Request::Stop).await;
}

#[tokio::test]
async fn catalog_pages_cover_all_project_definitions_and_activations() {
    use aq_playbook_host::runner::{CatalogKind, CatalogQuery, catalog_inspection::CatalogRecord};
    let (owner, _) = owner().await;
    let policy = artifact("delivery", "ok");
    let catalog = catalog(std::slice::from_ref(&policy));
    let projects: Vec<_> = (1..=80).map(|n| (Uuid::from_u128(n), &policy)).collect();
    reconcile(&owner, &catalog, &projects).await;
    let expected: BTreeSet<_> = projects
        .iter()
        .map(|(p, _)| binding(*p, "delivery"))
        .collect();
    for kind in [CatalogKind::Definitions, CatalogKind::Activations] {
        let mut query = CatalogQuery::first(kind, 25);
        let mut found = BTreeSet::new();
        loop {
            let page = owner
                .inspect_catalog(query.clone(), Duration::from_secs(10))
                .await
                .unwrap();
            for item in page.items {
                let binding = match item.record {
                    CatalogRecord::Definition(definition) => {
                        assert_eq!(kind, CatalogKind::Definitions);
                        assert!(definition.scope.starts_with("project:"));
                        definition.name
                    }
                    CatalogRecord::Activation(activation) => {
                        assert_eq!(kind, CatalogKind::Activations);
                        activation.binding
                    }
                };
                assert!(found.insert(binding));
            }
            let Some(next) = page.next_cursor else { break };
            query.after = Some(next);
            query.expected = Some(page.stamp);
        }
        assert_eq!(found, expected);
    }
    call(&owner, Request::Stop).await;
}
