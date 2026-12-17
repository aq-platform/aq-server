use aq_playbook_host::{
    model::{Registry, Schema},
    plugins::{OutputError, validate_output},
};
use serde_json::json;
use std::{collections::BTreeMap, fs, path::Path};

#[test]
fn existing_contract_fingerprints_match_pre_refactor_baseline() {
    // Captured from frozen main 5b41f89841b2141944de6acb8435d0b8c77f8715,
    // including model defaults and the ordered sets serialized by fingerprint().
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let golden: BTreeMap<String, BTreeMap<String, String>> = serde_json::from_str(include_str!(
        "../fixtures/plugin-contract-fingerprints.json"
    ))
    .unwrap();
    for (path, expected) in golden {
        let registry: Registry =
            serde_json::from_slice(&fs::read(root.join(&path)).unwrap()).unwrap();
        let actual: BTreeMap<_, _> = registry
            .commands
            .iter()
            .map(|(name, command)| (name.clone(), command.fingerprint().unwrap()))
            .collect();
        assert_eq!(actual, expected, "{path}");
    }
}

#[test]
fn shared_output_validation_checks_outcome_schema_canonical_form_and_budget() {
    let mut registry: Registry = serde_json::from_str(include_str!(
        "../../../aq-server/tests/fixtures/plugins/test/contracts/registry.json"
    ))
    .unwrap();
    let command = registry.commands.get_mut("ext.test.ping").unwrap();
    assert_eq!(
        validate_output(command, "ok", &json!({"environment":[]})),
        Ok(())
    );
    assert_eq!(
        validate_output(command, "refused", &json!({"reason":"unavailable"})),
        Ok(())
    );
    assert_eq!(
        validate_output(command, "absent", &json!({})),
        Err(OutputError::UnknownOutcome)
    );
    assert_eq!(
        validate_output(command, "ok", &json!({"environment":1})),
        Err(OutputError::Schema)
    );
    let output = json!({"environment":[]});
    command.max_payload_bytes = serde_json::to_vec(&output).unwrap().len();
    assert_eq!(validate_output(command, "ok", &output), Ok(()));
    command.max_payload_bytes -= 1;
    assert_eq!(
        validate_output(command, "ok", &output),
        Err(OutputError::PayloadBudget)
    );
    // Fractional values fail the schema before canonical encoding, as before.
    command.outcomes.insert(
        "number".into(),
        Schema::Integer {
            minimum: 0,
            maximum: 2,
        },
    );
    assert_eq!(
        validate_output(command, "number", &json!(1.5)),
        Err(OutputError::Schema)
    );
}
