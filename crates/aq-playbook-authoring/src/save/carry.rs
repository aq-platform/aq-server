//! Carry fixtures forward without changing any previously proven fact or expectation.
use super::*;
use aq_playbooks_model::Schema;
use aq_playbooks_simulation::cases::CaseReturn;

fn extends(old: &Value, new: &Value) -> bool {
    match (old, new) {
        (Value::Object(a), Value::Object(b)) => a
            .iter()
            .all(|(key, value)| b.get(key).is_some_and(|next| extends(value, next))),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| extends(a, b))
        }
        _ => old == new,
    }
}

pub(super) fn forward(previous: &[Case], written: &[Case]) -> Vec<Case> {
    previous.iter().map(|old| {
        written.iter().find(|new| {
            // Only additions to return outputs are migration. Starts, stubs,
            // return outcomes/order and expectations retain their proven values.
            let mut candidate = (*new).clone();
            candidate.returns = old.returns.clone();
            candidate == *old && extends(
                &serde_json::to_value(&old.returns).expect("case returns"),
                &serde_json::to_value(&new.returns).expect("case returns"),
            ) && old.returns.keys().eq(new.returns.keys())
        }).unwrap_or(old).clone()
    }).collect()
}

fn missing(schema: &Schema, value: &Value, at: &str, found: &mut Vec<String>) {
    match (schema, value) {
        (Schema::Object { properties, required }, Value::Object(fields)) => {
            for name in required {
                if !fields.contains_key(name) {
                    found.push(format!("{at}.{name}"));
                }
            }
            for (name, value) in fields {
                if let Some(schema) = properties.get(name) {
                    missing(schema, value, &format!("{at}.{name}"), found);
                }
            }
        }
        (Schema::Array { items, .. }, Value::Array(values)) => {
            for (index, value) in values.iter().enumerate() {
                missing(items, value, &format!("{at}[{index}]"), found);
            }
        }
        (Schema::Nullable { inner }, value) if !value.is_null() => missing(inner, value, at, found),
        _ => {}
    }
}

pub(super) fn problems(
    artifact: &Artifact,
    children: &[Artifact],
    cases: &[Case],
) -> Vec<String> {
    let mut problems = BTreeSet::new();
    for case in cases {
        for (command, returns) in &case.returns {
            let contract = std::iter::once(artifact).chain(children).find_map(|a| a.content.registry.commands.get(command));
            let Some(contract) = contract else { continue };
            for (index, answer) in returns.iter().enumerate() {
                let (CaseReturn::Answer { outcome, output } | CaseReturn::AtOnce { outcome, output, .. }) = answer else { continue };
                if let Some(schema) = contract.outcomes.get(outcome) {
                    let mut paths = vec![];
                    missing(schema, output, "output", &mut paths);
                    for path in paths {
                        problems.insert(format!("case {:?}: returns.{command}[{index}] ({outcome}) missing fact {path}", case.name));
                    }
                }
            }
        }
    }
    problems.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_change_names_every_case_and_carries_facts_without_retirement() {
        let config = Config::default();
        let mut inputs = super::super::tests::inputs();
        let draft = super::super::tests::draft();
        let cases = super::super::tests::cases();
        let saved = check_saved(&draft, &cases, &inputs, &config).unwrap();
        inputs.previous = Some(saved.artifact);
        inputs.previous_cases = cases.clone();
        let contract = inputs.catalog.commands.get_mut("work.read").unwrap();
        let schema = contract.outcomes.get_mut("observed").unwrap();
        let Schema::Object { properties, required } = schema else { panic!("object output") };
        for name in ["new_fact", "another_fact"] {
            properties.insert(name.into(), Schema::Boolean);
            required.insert(name.into());
        }
        let refused = check_saved(&draft, &cases, &inputs, &config).unwrap_err();
        let mut carried = cases.clone();
        let mut affected = 0;
        for case in &mut carried {
            for answer in case.returns.get_mut("work.read").into_iter().flatten() {
                if let CaseReturn::Answer { outcome, output } = answer
                    && outcome == "observed"
                {
                    affected += 1;
                    assert!(refused.detail.contains(&format!("case {:?}", case.name)));
                    output["new_fact"] = json!(true);
                    output["another_fact"] = json!(false);
                }
            }
        }
        assert!(affected > 1);
        assert!(refused.detail.contains("output.new_fact"));
        assert!(refused.detail.contains("output.another_fact"));
        let saved = check_saved(&draft, &carried, &inputs, &config).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(saved.case_files, carried);
        assert!(saved.cases.as_array().unwrap().iter().all(|case| case["passed"] == true));
        assert!(saved.comparison.unwrap()["cases"]["retired"].is_null());
        // A rewrite of a proven value is not a carry-forward.
        let mut changed = carried.clone();
        changed[0].expect.outcome.push_str("-changed");
        assert_eq!(forward(&cases, &changed)[0], cases[0]);
    }
}
