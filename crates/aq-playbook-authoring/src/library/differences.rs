//! The case report carries observed calls; comparisons are derived from that
//! report and the previously saved case, never from an agent's explanation.
use crate::model::{Artifact, Operation};
use aq_playbooks_simulation::cases::{Case, CaseReport};
use serde_json::{Value, json};

pub(crate) fn between(
    reports: &[&CaseReport],
    previous: &[Case],
    artifact: &Artifact,
) -> Vec<Value> {
    let mut differences = Vec::new();
    for report in reports {
        let Some(case) = previous.iter().find(|case| case.name == report.name) else {
            continue;
        };
        differences.extend(observed(report, case, artifact, &[]));
    }
    differences
}

pub(crate) fn observed(
    report: &CaseReport,
    case: &Case,
    artifact: &Artifact,
    origins: &[String],
) -> Vec<Value> {
    let mut differences = Vec::new();
    let difference = |what: &str, step: &str, expected: Value, actual: Value| {
        json!({
            "case": case.name, "situation": case.situation, "playbook_id": artifact.content.playbook.id,
            "step_id": step, "what": what, "field": null, "expected": expected, "actual": actual,
        })
    };
    if report.outcome.as_deref() != Some(case.expect.outcome.as_str()) {
        let step = artifact
            .content
            .playbook
            .steps
            .iter()
            .find_map(|(id, step)| match &step.op {
                Operation::Return { outcome, .. }
                    if Some(outcome.as_str()) == report.outcome.as_deref() =>
                {
                    Some(id.as_str())
                }
                _ => None,
            })
            .unwrap_or_default();
        differences.push(difference(
            "outcome",
            step,
            json!(case.expect.outcome),
            json!(report.outcome),
        ));
    }
    for index in 0..case.expect.calls.len().max(report.calls.len()) {
        let expected = case.expect.calls.get(index);
        let actual = report.calls.get(index);
        match (expected, actual) {
            (Some(e), Some(a)) if e.command == a.command => {
                if e.input != a.input {
                    let mut fields = Vec::new();
                    changed_fields("input", &e.input, &a.input, &mut fields);
                    for (field, expected, actual) in fields {
                        let mut value = difference("call_input", &a.step, expected, actual);
                        value["field"] = json!(field);
                        value["playbook_id"] =
                            json!(origins.get(index).unwrap_or(&artifact.content.playbook.id));
                        differences.push(value);
                    }
                }
            }
            (e, a) => {
                if let Some(e) = e {
                    let step = artifact
                        .content
                        .playbook
                        .steps
                        .iter()
                        .find_map(|(id, step)| match &step.op {
                            Operation::Invoke { command, .. } if command.name == e.command => {
                                Some(id.as_str())
                            }
                            _ => None,
                        })
                        .unwrap_or_default();
                    differences.push(difference("missing_call", step, json!(e), Value::Null));
                }
                if let Some(a) = a {
                    let mut value = difference("extra_call", &a.step, Value::Null, json!(a));
                    value["playbook_id"] =
                        json!(origins.get(index).unwrap_or(&artifact.content.playbook.id));
                    differences.push(value);
                }
            }
        }
    }
    differences
}

// Keep field paths and values precise, including absent object keys.
fn changed_fields(
    path: &str,
    expected: &Value,
    actual: &Value,
    fields: &mut Vec<(String, Value, Value)>,
) {
    if expected == actual {
        return;
    }
    match (expected, actual) {
        (Value::Object(e), Value::Object(a)) => {
            let keys: std::collections::BTreeSet<_> = e.keys().chain(a.keys()).collect();
            for key in keys {
                let next = format!("{path}.{key}");
                match (e.get(key), a.get(key)) {
                    (Some(e), Some(a)) => changed_fields(&next, e, a, fields),
                    (e, a) => fields.push((
                        next,
                        e.cloned().unwrap_or(Value::Null),
                        a.cloned().unwrap_or(Value::Null),
                    )),
                }
            }
        }
        _ => fields.push((path.into(), expected.clone(), actual.clone())),
    }
}
