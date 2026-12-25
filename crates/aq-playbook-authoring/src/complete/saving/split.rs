//! A first split: a previous single playbook with more cases than a parent
//! may hold, authored again as a parent that calls a child.
use super::*;
use crate::save::tests::{cases, draft, inputs};
use aq_playbooks_simulation::cases::MAX_CASES;

/// The worked example's `read`, `check` and `remind` steps moved into a
/// child `notify`; the parent waits and calls it. `body` is what the child
/// sends.
fn family(body: &str) -> (Value, Value) {
    let single = draft();
    let mut parent = single.clone();
    let steps = parent["steps"].as_object_mut().unwrap();
    let mut moved = serde_json::Map::new();
    for name in ["read", "check", "remind"] {
        moved.insert(name.into(), steps.remove(name).unwrap());
    }
    steps.insert(
        "notify".into(),
        json!({
            "op": {"kind": "call", "dependency": "notify", "entry": "main", "mode": "wait",
                "bind": "notified",
                "input": {"op": "object", "fields": {"task": {"op": "ref", "root": "input", "path": ["task"]}}}},
            "edges": {"reminded": "reminded", "described": "described", "unreadable": "unreadable",
                "failed": "failed", "cancelled": "failed"},
            "on_error": "failed"
        }),
    );
    steps["wait"]["edges"]["timeout"] = json!("notify");
    parent["source_map"] = json!({"ready": 3, "wait": 3, "notify": 6});
    moved["remind"]["op"]["input"]["fields"]["body"]["value"] = json!(body);
    for outcome in ["reminded", "described", "unreadable", "failed"] {
        moved.insert(outcome.into(), single["steps"][outcome].clone());
    }
    let outcomes: serde_json::Map<String, Value> =
        ["reminded", "described", "unreadable", "failed"]
            .into_iter()
            .map(|o| (o.to_owned(), json!({"type": "null"})))
            .collect();
    let task = single["entries"]["main"]["input"]["properties"]["task"].clone();
    let child = json!({
        "purpose": "Remind the owner when a task still has no description",
        "entries": {"main": {
            "input": {"type": "object", "properties": {"task": task}, "required": ["task"]},
            "outcomes": outcomes,
            "start": "read"
        }},
        "triggers": [],
        "steps": moved,
        "source_map": {"read": 6, "check": 6, "unreadable": 7, "remind": 10}
    });
    (parent, child)
}

/// What the run writes again on the parent: each case of the worked example
/// with the child's result in place of the host's returns.
fn parent_cases() -> Vec<Case> {
    (cases().into_iter())
        .map(|mut case| {
            if !case.expect.calls.is_empty() {
                case.returns.clear();
                case.expect.calls.clear();
                case.calls = serde_json::from_value(
                    json!({"notify": {"outcome": case.expect.outcome, "output": null}}),
                )
                .unwrap();
            }
            case
        })
        .collect()
}

/// The child's own cases: each example case that reaches the host, started
/// at the child's entry. `body` is what they expect the child to send.
fn child_cases(body: &str) -> Vec<Case> {
    (cases().into_iter())
        .filter(|case| !case.expect.calls.is_empty())
        .map(|mut case| {
            let aq_playbooks_simulation::cases::CaseStart::Event { payload, .. } = &case.start
            else {
                unreachable!("the worked cases start from an event")
            };
            let input = json!({"task": payload["subject"]});
            case.start =
                serde_json::from_value(json!({"kind": "entry", "entry": "main", "input": input}))
                    .unwrap();
            for call in &mut case.expect.calls {
                if call.command == "message.send" {
                    call.input["body"] = json!(body);
                }
            }
            case
        })
        .collect()
}

/// The previous single playbook, sealed with more cases than a parent may
/// hold: each worked case five times over.
fn previous() -> (save::Inputs, Vec<Case>) {
    let mut after = inputs();
    let sealed = save::check_saved(&draft(), &cases(), &after, &Config::default()).unwrap();
    let previous: Vec<Case> = (0..5)
        .flat_map(|k| {
            cases().into_iter().map(move |mut case| {
                if k > 0 {
                    case.name = format!("{}-{k}", case.name);
                }
                case
            })
        })
        .collect();
    assert!(previous.len() > MAX_CASES);
    after.previous = Some(sealed.artifact);
    after.previous_cases = previous.clone();
    (after, previous)
}

fn claim(body: &str) -> Claim {
    let (parent, child) = family(body);
    Claim {
        draft: parent,
        cases: parent_cases(),
        artifact: String::new(),
        children: vec![SavedChild {
            name: "notify".into(),
            draft: child,
            cases: child_cases(body),
            artifact: String::new(),
        }],
    }
}

const SAME: &str = "This task has had no description for ten minutes. Please add one, so that it can be worked on.";

#[test]
fn a_first_split_with_unchanged_behaviour_is_saved() {
    let (inputs, previous) = previous();
    let config = Config::default();
    let checked = check_set(&config, claim(SAME), &inputs, &Default::default(), vec![])
        .unwrap_or_else(|refused| panic!("{refused:?}"));
    assert_eq!(checked.children.len(), 1);
    let parent = checked.parent;
    assert!(!parent.artifact.content.dependencies.is_empty());
    // Every previous case is still a case of the new parent.
    assert_eq!(parent.case_files.len(), previous.len());
    let listed = parent.cases.as_array().unwrap();
    assert_eq!(listed.len(), previous.len());
    assert!(listed.iter().all(|c| c["passed"] == true), "{listed:?}");
    let comparison = parent.comparison.unwrap();
    let dropped = comparison["cases"]["dropped"].as_array().unwrap();
    assert_eq!(dropped.len(), previous.len() - cases().len());
    // A dropped case that reaches the host went through the child: its
    // result is the child's last call, not a blocked call.
    let carried = listed
        .iter()
        .find(|c| c["name"] == "changed-and-still-bare-1");
    let result = carried.unwrap()["result"].as_str().unwrap();
    assert!(result.starts_with("Message send"), "{result}");
}

#[test]
fn a_split_that_changes_a_previous_case_is_a_question_naming_it() {
    let (inputs, _) = previous();
    let config = Config::default();
    let changed = "Please describe this task.";
    let asked = check_set(
        &config,
        claim(changed),
        &inputs,
        &Default::default(),
        vec![],
    )
    .err()
    .expect("the family sends another message than the previous cases proved");
    assert!(
        (asked.regressed.iter()).any(|name| name == "changed-and-still-bare-1"),
        "{asked:?}"
    );
    // Only the cases that send the message regressed.
    assert!(
        !(asked.regressed.iter()).any(|name| name.starts_with("task-gone")),
        "{asked:?}"
    );
    assert!(
        asked.owner.contains("changed-and-still-bare-1"),
        "{}",
        asked.owner
    );
    assert!(
        asked.owner.contains("no longer does what"),
        "{}",
        asked.owner
    );
}

#[cfg(feature = "scoped_playbooks")]
#[test]
fn scoped_feedback_identifies_the_child_and_intended_replaces_only_named_cases() {
    let (inputs, old) = previous();
    let config = Config::default();
    let refused = check_set(
        &config,
        claim("Please describe this task."),
        &inputs,
        &Default::default(),
        vec![],
    )
    .err()
    .unwrap();
    assert!(!refused.differences.is_empty());
    for difference in &refused.differences {
        assert_eq!(
            difference["playbook_id"],
            format!("{}.notify", inputs.record.id)
        );
        assert_eq!(difference["step_id"], "remind");
        assert_eq!(difference["field"], "input.body");
        assert_eq!(difference["expected"], SAME);
        assert_eq!(difference["actual"], "Please describe this task.");
    }
    let accepted = check_set_accepted(
        &config,
        claim("Please describe this task."),
        &inputs,
        &Default::default(),
        vec![],
        refused.differences,
    )
    .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(accepted.parent.case_files.len(), old.len());
    for case in &accepted.parent.case_files {
        let prior = old.iter().find(|c| c.name == case.name).unwrap();
        if case
            .expect
            .calls
            .iter()
            .any(|c| c.command == "message.send")
        {
            assert_eq!(
                case.expect
                    .calls
                    .iter()
                    .find(|c| c.command == "message.send")
                    .unwrap()
                    .input["body"],
                "Please describe this task."
            );
        } else {
            assert_eq!(case, prior);
        }
    }
}

#[cfg(feature = "scoped_playbooks")]
#[test]
fn intended_retires_the_cases_that_cannot_finish_and_replaces_the_others() {
    let (mut inputs, _) = previous();
    // The new playbook has no such entry, so the case cannot even start.
    let stuck = "changed-and-still-bare-1";
    let old = inputs.previous_cases.iter_mut().find(|c| c.name == stuck);
    old.unwrap().start =
        serde_json::from_value(json!({"kind": "entry", "entry": "gone", "input": {}})).unwrap();
    let config = Config::default();
    let changed = "Please describe this task.";
    let check = |inputs: &save::Inputs, accepted| {
        let calls = Default::default();
        check_set_accepted(&config, claim(changed), inputs, &calls, vec![], accepted)
    };
    let asked = check(&inputs, vec![]).err().unwrap();
    assert!(asked.regressed.iter().any(|name| name == stuck));
    let saved = check(&inputs, asked.differences)
        .unwrap_or_else(|e| panic!("{e:?}"))
        .parent;
    assert_eq!(
        saved.comparison.as_ref().unwrap()["cases"]["retired"],
        json!([stuck])
    );
    let names = |cases: &[Case]| -> Vec<String> { cases.iter().map(|c| c.name.clone()).collect() };
    let mut kept = names(&inputs.previous_cases);
    kept.retain(|name| name != stuck);
    assert_eq!(names(&saved.case_files), kept);
    let replaced = saved.case_files.iter();
    let replaced = replaced
        .filter(|c| c.name.starts_with("changed-and-still-bare"))
        .flat_map(|c| &c.expect.calls)
        .filter(|call| call.command == "message.send");
    assert!(replaced.clone().count() > 0);
    assert!(
        replaced
            .into_iter()
            .all(|call| call.input["body"] == changed)
    );
    // The next compile starts from the saved cases and asks nothing.
    inputs.previous = Some(saved.artifact);
    inputs.previous_cases = saved.case_files;
    let again = check(&inputs, vec![]).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(again.parent.comparison.unwrap()["cases"]["retired"].is_null());
}
