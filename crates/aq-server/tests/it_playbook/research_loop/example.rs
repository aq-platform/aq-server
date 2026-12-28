//! The example research policy (epic research-loops, task B9): the authoring
//! workspace in `fixtures/research-policy`, which
//! `docs/operations/research-loops.md` walks through.
//!
//! Real here: the server's record, catalog 2.11.0 as a research source is
//! authored against, and the server's own check of a save
//! (`aq_playbook_authoring::check_saved`: seal from the server's inputs, then
//! run every case). Nothing here starts a run.
use aq_playbook_authoring::{
    self as authoring, Inputs, SourceKind, SourceRecord, compiler::draft, request,
    simulation::cases::Case,
};
use serde_json::Value;
use std::{collections::BTreeSet, path::PathBuf};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/it_playbook/fixtures/research-policy")
}

fn json(path: &str) -> Value {
    let text = std::fs::read_to_string(dir().join(path)).unwrap();
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn names(value: &Value) -> BTreeSet<String> {
    serde_json::from_value(value.clone()).unwrap()
}

/// The example's source as `playbook.source.register` records it.
fn record() -> (SourceRecord, String) {
    let file = json("record.json");
    let (commands, events) = (names(&file["commands"]), names(&file["events"]));
    let (_, capabilities) = request::registration_catalog(&commands, &events).unwrap();
    let record = SourceRecord {
        id: file["id"].as_str().unwrap().into(),
        kind: SourceKind::Registered,
        binding: file["binding"].as_str().unwrap().into(),
        scope: file["scope"].as_str().unwrap().into(),
        purpose: file["purpose"].as_str().unwrap().into(),
        judgment_purpose: aq_internal_work::Purpose::PlaybookCall,
        commands,
        events,
        capabilities,
        facts: vec![],
        callees: vec![],
        revision: 0,
    };
    (record, file["facts_version"].as_str().unwrap().into())
}

/// The case files, by name.
fn cases() -> Vec<Case> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir().join("cases"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    (paths.into_iter())
        .map(|path| {
            let text = std::fs::read_to_string(&path).unwrap();
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path:?}: {e}"))
        })
        .collect()
}

/// The workspace's record and catalog are the ones the server writes for an
/// authoring agent of this source, so the example cannot drift from it.
#[test]
fn the_example_workspace_is_what_the_server_authors_a_research_source_against() {
    let (record, facts_version) = record();
    let engine = serde_json::to_value(request::engine_record(&record, &facts_version)).unwrap();
    assert_eq!(json("record.json"), engine);
    let catalog = request::catalog_for(&record, &request::pinned_catalog(&record).unwrap());
    let catalog = serde_json::to_value(catalog.unwrap()).unwrap();
    assert!(
        json("catalog.json") == catalog,
        "catalog.json differs from the server's; it is:\n{}",
        serde_json::to_string_pretty(&catalog).unwrap()
    );
    assert_eq!(json("facts.json"), serde_json::json!({}));
}

/// The example compiles and every case passes, as the server checks a save.
#[test]
fn the_example_policy_compiles_and_passes_its_cases() {
    let workspace = draft::Workspace::read(&dir()).unwrap_or_else(|f| panic!("{f:?}"));
    assert_eq!(draft::check(&workspace), vec![]);
    let (record, facts_version) = record();
    let inputs = Inputs {
        grant_capabilities: record.capabilities.clone(),
        markdown: workspace.markdown.clone(),
        catalog: request::pinned_catalog(&record).unwrap(),
        facts: workspace.facts.clone(),
        facts_version,
        record,
        previous: None,
        previous_cases: vec![],
    };
    let cases = cases();
    let config = authoring::Config::default();
    let saved = authoring::check_saved(&workspace.draft, &cases, &inputs, &config)
        .unwrap_or_else(|refusal| panic!("{refusal:?}"));
    let views = saved.cases.as_array().unwrap();
    assert_eq!(views.len(), cases.len());
    assert!(
        views.iter().all(|case| case["passed"] == true),
        "{views:#?}"
    );
    // Every way a round ends is a case's expected outcome, except a failure
    // of the policy itself.
    let expected: BTreeSet<&str> = (cases.iter())
        .map(|case| case.expect.outcome.as_str())
        .collect();
    let outcomes = &workspace.draft["entries"]["main"]["outcomes"];
    let declared: BTreeSet<&str> = (outcomes.as_object().unwrap().keys())
        .map(String::as_str)
        .filter(|outcome| *outcome != "failed")
        .collect();
    assert_eq!(expected, declared);
}

/// The run stage's timeout is a literal of the playbook (30 minutes), given
/// to the batch, and its join waits slightly longer; every join's deadline
/// added up stays within the playbook's `max_duration_ms` (default 24 hours).
#[test]
fn the_run_stage_deadline_is_a_literal_and_its_join_waits_slightly_longer() {
    let draft = json("draft.json");
    let steps = &draft["steps"];
    let batch = |step: &str| &steps[step]["op"]["input"]["fields"]["deadline_ms"];
    let join = |step: &str| steps[step]["op"]["deadline_ms"].as_i64().unwrap();
    assert_eq!(batch("run")["op"], "literal");
    let run = batch("run")["value"].as_i64().unwrap();
    assert_eq!(run, 30 * 60_000);
    assert!(run < join("await_run") && join("await_run") <= run + 10 * 60_000);
    for (stage, wait) in [("plan", "await_plan"), ("review", "await_review")] {
        assert!(batch(stage)["value"].as_i64().unwrap() < join(wait));
    }
    assert!(draft.get("limits").is_none(), "the default limits apply");
    let waits = join("await_plan") + join("await_run") + join("await_review");
    assert!(waits < 86_400_000);
}
