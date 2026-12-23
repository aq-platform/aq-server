//! A shared installation upgraded while a literal-scope merge was still running.
use super::*;
use aq_playbook_host::runner::{Engine, IntentStatus, RunStatus};
use serde_json::json;

const NS: &str = "old-merge";
const OP: &str = "00000000-0000-4000-8000-000000000003";
const PROJECT: &str = "project:00000000-0000-4000-8000-000000000002";
const PRODUCER: &str = "aq.host.bridge@1";
const EVENT: &str = "aq.delivery.completed";
const COMMAND: &str = "pull_request.merge";

/// Capture the original intent and handle, including the deadline expiry
/// that turns accepted into unknown before the external outcome arrives.
fn pending(store: &MemoryStorage, registry: &Registry) -> (String, String) {
    let seed = Engine::new(store.clone(), NS, "fixture").unwrap();
    let command = &registry.commands[COMMAND];
    let mut content = common::artifact().content;
    content.registry = registry.clone();
    content.playbook.required_capabilities = command.capabilities.clone();
    content.playbook.entries.get_mut("main").unwrap().start = "merge".into();
    content.playbook.steps.insert(
        "merge".into(),
        Step {
            op: Operation::Invoke {
                command: ContractRef {
                    name: COMMAND.into(),
                    fingerprint: command.fingerprint().unwrap(),
                },
                input: Expr::literal(
                    json!({"task":"example","method":"merge","expected_head_sha":"a".repeat(40)}),
                ),
                bind: "merge_op".into(),
                retry: None,
            },
            edges: command
                .outcomes
                .keys()
                .map(|name| (name.clone(), "done".into()))
                .collect(),
            on_error: Some("done".into()),
        },
    );
    let artifact = Artifact::seal(content).unwrap();
    let digest = artifact.digest.clone();
    seed.install(artifact).unwrap();
    let authority = Authority {
        actor: "aq.playbook.grant/00000000-0000-4000-8000-000000000001/1".into(),
        capabilities: command.capabilities.clone(),
        ..common::authority()
    };
    seed.activate("test", &digest, authority.clone()).unwrap();
    let run = seed
        .admit("test", "main", Value::Null, authority, 1)
        .unwrap();
    seed.advance(&run, 2).unwrap();
    let id = seed
        .snapshot()
        .unwrap()
        .intents
        .keys()
        .next()
        .unwrap()
        .clone();
    seed.record_result(&id, DispatchResult::Accepted { handle: OP.into() }, 3)
        .unwrap();
    seed.advance(&run, 4).unwrap();
    seed.advance(&run, 5).unwrap();
    seed.advance(&run, 70_000).unwrap();
    let state = seed.snapshot().unwrap();
    assert_eq!(state.intents[&id].status, IntentStatus::Unknown);
    assert_eq!(state.runs[&run].status, RunStatus::Finishing);
    // The current installation also has the derived scoped delivery catalog.
    let mut current = state.artifacts[&digest].content.clone();
    current.playbook.id = "current".into();
    current.source.header.id = "current".into();
    current.playbook.scope = PROJECT.into();
    current.source.header.scope = PROJECT.into();
    project_scopes::registry(&mut current.registry);
    let Operation::Invoke { command, .. } =
        &mut current.playbook.steps.get_mut("merge").unwrap().op
    else {
        unreachable!()
    };
    command.fingerprint = current.registry.commands[COMMAND].fingerprint().unwrap();
    seed.install(Artifact::seal(current).unwrap()).unwrap();
    seed.release().unwrap();
    (run, id)
}

#[tokio::test]
async fn only_the_pinned_grant_and_handle_can_finish_a_legacy_merge() {
    for change in [
        "grant",
        "authority",
        "handle",
        "causation",
        "producer",
        "contract",
        "none",
    ] {
        let store = MemoryStorage::retaining_settled();
        let mut registry: Registry = serde_json::from_str(include_str!(
            "../../../../vendor/aq-host-catalog-2.3.0/registry.json"
        ))
        .unwrap();
        registry
            .commands
            .retain(|name, _| matches!(name.as_str(), COMMAND | "operation.get"));
        registry.events.retain(|name, _| name == EVENT);
        let (run, id) = pending(&store, &registry);
        if matches!(change, "grant" | "authority") {
            store.acquire(NS, "fixture").unwrap();
            let mut snapshot = store.load(NS).unwrap();
            let authority = &mut snapshot.state.intents.get_mut(&id).unwrap().authority;
            if change == "grant" {
                authority.actor = "aq.playbook.grant/00000000-0000-4000-8000-000000000004/1".into();
            } else {
                authority.scope = "project:00000000-0000-4000-8000-000000000005".into();
            }
            store
                .compare_and_swap(NS, "fixture", snapshot.revision, &snapshot.state)
                .unwrap();
            store.release(NS, "fixture").unwrap();
        }
        let mut event = EventEnvelope {
            producer: PRODUCER.into(),
            event_id: "completion".into(),
            contract: ContractRef {
                name: EVENT.into(),
                fingerprint: registry.events[EVENT].fingerprint().unwrap(),
            },
            scope: PROJECT.into(),
            correlation: BTreeMap::from([(
                "operation".into(),
                if change == "handle" { "wrong" } else { OP }.into(),
            )]),
            subject: None,
            revision: None,
            causation: Some(if change == "causation" {
                "another".into()
            } else {
                id.clone()
            }),
            occurred_at_ms: Some(70_001),
            observed_at_ms: Some(70_001),
            payload: json!({"outcome":"merged","output":{}}),
        };
        if change == "contract" {
            event.contract.fingerprint = hash_bytes(b"foreign contract");
        }
        let inspect = store.clone();
        let counts = Counts::default();
        let peer = counts.clone();
        let owner = Owner::start_registered(
            Registration::new(NS.into(), aq_playbook_host::Limits::default(), registry),
            move || Ok(store),
            move |_| {
                Ok(Peer {
                    counts: peer,
                    mode: HostMode::Dispatch,
                })
            },
        )
        .await
        .unwrap();
        let send = || Request::Event {
            authenticated_producer: if change == "producer" {
                "another"
            } else {
                PRODUCER
            }
            .into(),
            epoch: 0,
            event: Box::new(event.clone()),
            requested_at_ms: None,
            now_ms: 70_002,
        };
        let result = owner.call(send(), DEADLINE).await;
        if change == "none" {
            assert_eq!(result.unwrap()["duplicate"], false);
            let state = inspect.load(NS).unwrap().state;
            let accepted = &state.events.values().next().unwrap().envelope;
            assert_eq!(accepted.scope, "project");
            assert_eq!(accepted.contract, event.contract);
            drive(&owner, 70_003).await;
            assert_eq!(
                inspect.settled_run(NS, &run).unwrap().status,
                RunStatus::Completed
            );
            assert_eq!(
                owner.call(send(), DEADLINE).await.unwrap()["duplicate"],
                true
            );
            let mut changed = send();
            let Request::Event { event, .. } = &mut changed else {
                unreachable!()
            };
            event.payload["outcome"] = json!("conflict");
            assert!(owner.call(changed, DEADLINE).await.is_err());
        } else {
            if matches!(change, "producer" | "contract") {
                assert!(result.is_err());
            } else {
                result.unwrap();
                let state = inspect.load(NS).unwrap().state;
                assert_eq!(
                    state.events.values().next().unwrap().envelope.scope,
                    PROJECT
                );
            }
            drive(&owner, 70_003).await;
            assert_eq!(
                inspect.load(NS).unwrap().state.intents[&id].status,
                IntentStatus::Unknown,
                "{change}"
            );
        }
        assert_eq!(counts.dispatch.load(Ordering::SeqCst), 0);
        owner.call(Request::Stop, DEADLINE).await.unwrap();
    }
}
