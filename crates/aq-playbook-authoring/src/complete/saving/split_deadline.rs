//! A previous async case must keep its timeout path after extraction to a child.
use super::*;
use aq_playbooks_compiler::docs;

fn example(path: &str) -> &'static str {
    let path = format!("escalate-on-judgment/{path}");
    docs::example_files()
        .into_iter()
        .find(|(p, _)| *p == path)
        .unwrap()
        .1
}

fn fixture(changed: bool) -> (save::Inputs, Claim) {
    let record: draft::SourceRecord = serde_json::from_str(example("record.json")).unwrap();
    let mut inputs = save::tests::inputs();
    inputs.record.id = record.id;
    inputs.record.binding = record.binding;
    inputs.record.purpose = record.purpose;
    inputs.record.commands = record.commands;
    inputs.record.events = record.events;
    inputs.record.capabilities = record.capabilities.clone();
    inputs.grant_capabilities = record.capabilities;
    inputs.markdown = example("source.md").into();
    inputs.facts = serde_json::from_str(example("facts.json")).unwrap();
    let single: Value = serde_json::from_str(example("draft.json")).unwrap();
    let cases: Vec<Case> = docs::example_files()
        .into_iter()
        .filter(|(path, _)| path.starts_with("escalate-on-judgment/cases/"))
        .map(|(_, text)| serde_json::from_str::<Case>(text).unwrap())
        .filter(|case| {
            [
                "judgment-never-answers",
                "judgment-fails",
                "low-risk",
                "owner-chose",
                "task-gone",
            ]
            .contains(&case.name.as_str())
        })
        .collect();
    let sealed = save::check_saved(&single, &cases, &inputs, &Config::default()).unwrap();
    inputs.previous = Some(sealed.artifact);
    inputs.previous_cases = cases.clone();

    let mut child = single.clone();
    child["triggers"] = json!([]);
    let mut parent = single.clone();
    let mut edges = serde_json::Map::new();
    let mut steps = serde_json::Map::new();
    for outcome in ["routed", "unroutable", "skipped", "refused", "failed"] {
        edges.insert(
            outcome.into(),
            json!(if changed && outcome == "routed" {
                "skipped"
            } else {
                outcome
            }),
        );
        steps.insert(outcome.into(), single["steps"][outcome].clone());
    }
    if changed {
        steps.remove("routed");
    }
    edges.insert("cancelled".into(), json!("failed"));
    steps.insert(
        "read".into(),
        json!({
            "op": {"kind": "call", "dependency": "classify", "entry": "main", "mode": "wait",
                "bind": "classified", "input": {"op": "ref", "root": "input", "path": []}},
            "edges": edges, "on_error": "failed"
        }),
    );
    parent["steps"] = Value::Object(steps);
    parent["source_map"] = json!({"read": 3});
    let parent_cases = cases
        .iter()
        .cloned()
        .map(|mut case| {
            case.name = format!("parent-{}", case.name);
            case.calls = serde_json::from_value(json!({"classify": {
                "outcome": case.expect.outcome, "output": null
            }}))
            .unwrap();
            case.returns.clear();
            case.expect.calls.clear();
            if changed && case.expect.outcome == "routed" {
                case.expect.outcome = "skipped".into();
            }
            case
        })
        .collect();
    let child_cases = cases
        .into_iter()
        .map(|mut case| {
            let aq_playbooks_simulation::cases::CaseStart::Event { payload, .. } = &case.start
            else {
                panic!("the worked cases start from an event")
            };
            case.start = serde_json::from_value(json!({"kind": "entry", "entry": "main",
            "input": {"task": payload["subject"]}}))
            .unwrap();
            case
        })
        .collect();
    (
        inputs,
        Claim {
            draft: parent,
            cases: parent_cases,
            artifact: String::new(),
            children: vec![SavedChild {
                name: "classify".into(),
                draft: child,
                cases: child_cases,
                artifact: String::new(),
            }],
        },
    )
}

#[test]
fn a_split_preserves_a_previous_never_answers_case() {
    let (inputs, claim) = fixture(false);
    let checked = check_set(
        &Config::default(),
        claim,
        &inputs,
        &Default::default(),
        vec![],
    )
    .unwrap_or_else(|refused| panic!("{refused:?}"));
    assert_eq!(checked.children.len(), 1);
    let listed = checked.parent.cases.as_array().unwrap();
    let carried = listed
        .iter()
        .find(|c| c["name"] == "judgment-never-answers")
        .unwrap();
    assert_eq!(carried["passed"], true, "{carried}");
    assert!(
        carried["result"]
            .as_str()
            .unwrap()
            .starts_with("Work route"),
        "{carried}"
    );
}

#[test]
fn a_split_refuses_a_changed_never_answers_outcome() {
    let (inputs, claim) = fixture(true);
    let refused = check_set(
        &Config::default(),
        claim,
        &inputs,
        &Default::default(),
        vec![],
    )
    .err()
    .expect("the caller changed the timeout outcome");
    assert!(
        refused
            .regressed
            .iter()
            .any(|n| n == "judgment-never-answers"),
        "{refused:?}"
    );
}

#[test]
fn a_split_refuses_changed_calls_after_the_childs_join_timeout() {
    let (inputs, mut claim) = fixture(false);
    let child = &mut claim.children[0];
    child.draft["steps"]["assume"]["op"]["input"]["fields"]["level"]["value"] =
        json!("standard-high");
    for case in &mut child.cases {
        for call in &mut case.expect.calls {
            if call.command == "work.route" && call.input["classification"].is_null() {
                call.input["level"] = json!("standard-high");
            }
        }
    }
    let refused = check_set(
        &Config::default(),
        claim,
        &inputs,
        &Default::default(),
        vec![],
    )
    .err()
    .expect("the child changed the call made after its deadline");
    assert!(
        refused
            .regressed
            .iter()
            .any(|n| n == "judgment-never-answers"),
        "{refused:?}"
    );
    assert!(refused.detail.contains("input"), "{refused:?}");
}

#[test]
fn the_live_engine_fires_the_child_deadline_and_retains_unanswered_work() {
    use aq_playbooks_runner::{
        Authority, DispatchResult, Engine, FakeHost, MemoryStorage, RunStatus,
    };
    use aq_playbooks_simulation::cases::{CaseReturn, CaseStart};
    use std::collections::BTreeMap;

    let (inputs, claim) = fixture(false);
    let ws = save::workspace(&claim.draft, &inputs, &Default::default()).unwrap();
    let sealed = draft::seal_family(
        &ws,
        &[draft::ChildDraft {
            name: claim.children[0].name.clone(),
            draft: claim.children[0].draft.clone(),
        }],
    )
    .unwrap();
    let engine = Engine::new(MemoryStorage::default(), "deadline", "test").unwrap();
    let authority = Authority {
        actor: "case".into(),
        scope: inputs.record.scope.clone(),
        capabilities: inputs.grant_capabilities.clone(),
    };
    for artifact in [&sealed.children[0].artifact, &sealed.artifact] {
        engine.install(artifact.clone()).unwrap();
        engine
            .activate(
                &artifact.content.playbook.id,
                &artifact.digest,
                authority.clone(),
            )
            .unwrap();
    }
    let case = claim.children[0]
        .cases
        .iter()
        .find(|c| c.name == "judgment-never-answers")
        .unwrap();
    let CaseStart::Entry { entry, input } = &case.start else {
        unreachable!()
    };
    let root = engine
        .admit(
            &sealed.artifact.content.playbook.id,
            entry,
            input.clone(),
            authority,
            0,
        )
        .unwrap();
    let responses = case
        .returns
        .iter()
        .map(|(command, returns)| {
            let responses = returns
                .iter()
                .map(|given| match given {
                    CaseReturn::Answer { outcome, output } => DispatchResult::Completed {
                        outcome: outcome.clone(),
                        output: output.clone(),
                    },
                    CaseReturn::Pending { .. } => DispatchResult::Accepted {
                        handle: "never-answers".into(),
                    },
                    _ => unreachable!(),
                })
                .collect();
            (command.clone(), responses)
        })
        .collect::<BTreeMap<_, _>>();
    let mut host = FakeHost {
        responses,
        ..Default::default()
    };
    engine.drive(&mut host, 0, 100).unwrap();
    engine.drive(&mut host, 179_999, 100).unwrap();
    let state = engine.snapshot().unwrap();
    let child = state
        .runs
        .values()
        .find(|r| r.parent.as_deref() == Some(&root))
        .unwrap();
    assert_eq!(child.step, "await");
    assert_eq!(child.status, RunStatus::Waiting);
    engine.drive(&mut host, 180_000, 100).unwrap();
    let state = engine.snapshot().unwrap();
    let child = state
        .runs
        .values()
        .find(|r| r.parent.as_deref() == Some(&root))
        .unwrap();
    assert_eq!(child.status, RunStatus::Finishing);
    assert_eq!(child.pending_return, Some(("routed".into(), Value::Null)));
    assert!(!child.pending_failure);
    assert_eq!(state.runs[&root].status, RunStatus::Waiting);
    assert!(
        state
            .intents
            .values()
            .any(|i| i.run == child.id && i.command.name == "judgment.assess")
    );
    assert_eq!(host.dispatched.len(), 3); // read, never-answering judgment, fallback route
}
