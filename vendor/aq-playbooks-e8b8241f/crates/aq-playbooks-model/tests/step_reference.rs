use aq_playbooks_model::{Operation, Step, explain::step_reference};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn samples() -> BTreeMap<&'static str, Step> {
    let timer: Value = serde_json::from_str(include_str!(
        "../../aq-playbooks-compiler/authoring-examples/notify-when-ready/draft.json"
    ))
    .unwrap();
    let callee: Value = serde_json::from_str(include_str!(
        "../../aq-playbooks-compiler/authoring-examples/deliver-with-callee/draft.json"
    ))
    .unwrap();
    [
        ("Invoke", timer["steps"]["read"].clone()),
        ("Decide", timer["steps"]["check"].clone()),
        ("Wait", timer["steps"]["wait"].clone()),
        ("Call", callee["steps"]["land"].clone()),
        ("Join", callee["steps"]["await_build"].clone()),
        ("Return", timer["steps"]["reminded"].clone()),
        (
            "ForEach",
            json!({"op": {"kind": "for_each", "collection": {"op": "literal", "value": [1]},
                "item": "n", "body": "wait", "next": "read", "max_items": 1,
                "concurrency": 1, "on_failure": "stop"}, "edges": {}, "on_error": "failed"}),
        ),
    ]
    .into_iter()
    .map(|(variant, mut step)| {
        // Draft command shorthand is expanded to a ContractRef by the compiler.
        if variant == "Invoke" {
            step["op"]["command"] = json!({"name": "work.read", "fingerprint": "unused"});
        }
        (variant, serde_json::from_value(step).unwrap())
    })
    .collect()
}

#[test]
fn every_model_field_has_a_reference_entry() {
    // Read the declaration, not a duplicated list of field names. A newly added
    // field (even serde-defaulted) or kind must be covered. This deliberately
    // checks the source inventory as well as the serialized samples below.
    let source = include_str!("../src/lib.rs");
    let operation = source.split("pub enum Operation {\n").nth(1).unwrap();
    let operation = operation.split("\n}\n").next().unwrap();
    let samples = samples();
    let mut seen = 0;
    let mut page = None;
    for line in operation.lines() {
        if line.starts_with("    ") && !line.starts_with("        ") {
            if let Some(variant) = line.trim().strip_suffix(" {") {
                page = Some(step_reference(&samples[variant].op));
                seen += 1;
            }
        } else if let Some((field, _)) = line.trim().split_once(':') {
            assert!(
                page.unwrap().contains(&format!("| `{field}` |")),
                "missing field {field}"
            );
        }
    }
    assert_eq!(seen, samples.len());
    for step in samples.values() {
        let page = step_reference(&step.op);
        let serialized = serde_json::to_value(step).unwrap();
        for field in serialized.as_object().unwrap().keys() {
            assert!(page.contains(&format!("`{field}`")), "missing {field}");
        }
        for field in serialized["op"].as_object().unwrap().keys() {
            assert!(page.contains(&format!("| `{field}` |")), "missing {field}");
        }
    }
}

#[test]
fn references_have_standalone_openings_and_worked_examples() {
    for step in samples().values() {
        let page = step_reference(&step.op);
        let opening = page.split("\n## ").next().unwrap();
        let prose = opening.split("<!--").next().unwrap();
        assert!(prose.split_whitespace().count() < 120);
        for section in [
            "Saved run model",
            "Fields",
            "Exits",
            "What it writes",
            "Worked example",
        ] {
            assert!(page.contains(&format!("## {section}\n")));
        }
        let example = page
            .split("```json\n")
            .nth(1)
            .unwrap()
            .split("\n```")
            .next()
            .unwrap();
        let mut example: Value = serde_json::from_str(example).unwrap();
        if matches!(step.op, Operation::Invoke { .. }) {
            example["op"]["command"] = json!({"name": "work.read", "fingerprint": "unused"});
        }
        let example: Step = serde_json::from_value(example).unwrap();
        assert_eq!(example, *step);
    }
}
