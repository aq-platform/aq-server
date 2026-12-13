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
                        differences.push(difference(
                            "call_input",
                            &a.step,
                            e.input.clone(),
                            a.input.clone(),
                        ));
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
                        differences.push(difference("extra_call", &a.step, Value::Null, json!(a)));
                    }
                }
            }
        }
    }
    differences
}
