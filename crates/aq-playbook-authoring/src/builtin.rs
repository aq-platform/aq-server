//! The sources the server defines itself (spec 0013 section 7).
use crate::{SourceKind, SourceRecord};
use aq_internal_work::Purpose;
use aq_playbooks_compiler::draft;
use std::collections::BTreeSet;

/// The id of the source whose document says who takes each task.
pub const ROUTING: &str = "routing";
/// The binding its playbook is activated on.
pub const ROUTING_BINDING: &str = "aq.routing";
/// The fact provider that says what Settings offers.
pub const ROUTING_OPTIONS: &str = "routing_options";

/// The id of the source whose document says what happens to a task's result
/// (spec 0016 §8).
pub const DELIVERY: &str = "delivery";
/// The binding its playbook is activated on (`aq-playbook-domain`'s
/// `DELIVERY_BINDING`; a server test keeps the two equal).
pub const DELIVERY_BINDING: &str = "aq.delivery";

/// The id of the library playbook a task's agent starts to run its project's
/// required checks on its branch before it hands in (P34).
pub const CHECKS: &str = "checks";
/// Its binding; an agent starts it by its id (`playbook_id=checks`).
pub const CHECKS_BINDING: &str = "aq.checks";

/// The record of the `checks` source (catalog 2.14.0): it reads the task's
/// facts, publishes the task branch's current head, opens a draft pull
/// request, reruns failed checks of a head that already failed, waits for the
/// project's required checks and answers with their state, the failed names
/// and the log excerpt. It has no trigger: a task's own agent starts it.
pub fn checks() -> SourceRecord {
    let commands = [
        "work.read",
        "branch.publish",
        "pull_request.open",
        "pull_request.await_checks",
        "pull_request.rerun_checks",
    ]
    .map(String::from)
    .into();
    let mut record = SourceRecord {
        id: CHECKS.into(),
        kind: SourceKind::Builtin,
        binding: CHECKS_BINDING.into(),
        scope: "project".into(),
        purpose: "Run the project's required checks on a task's branch for its agent".into(),
        judgment_purpose: Purpose::PlaybookCall,
        commands,
        events: BTreeSet::new(),
        capabilities: BTreeSet::new(),
        facts: vec![],
        callees: Vec::new(),
        revision: 0,
    };
    let registry = crate::request::pinned_catalog(&record).expect("the checks catalog parses");
    record.capabilities = draft::retain_registry(&registry, &record.commands, &record.events)
        .map(|(_, capabilities)| capabilities)
        .unwrap_or_default();
    record
}

/// The record of the `routing` source: it reads a task, asks a structured
/// judgment and writes the route (or says the document allows nobody), when
/// the server says a task needs a route. Its judgments run as routing
/// classification. Its scope is `project`, the scope of every grant of the
/// namespace; that it serves the tasks of every project on the router is the
/// namespace's `installation_routing`, not the playbook's scope.
pub fn routing() -> SourceRecord {
    let names =
        |items: &[&str]| -> BTreeSet<String> { items.iter().map(|s| s.to_string()).collect() };
    let commands = names(&[
        "work.read",
        "judgment.assess",
        "work.route",
        "work.unroutable",
    ]);
    let events = names(&["aq.work.route_needed"]);
    let mut record = SourceRecord {
        id: ROUTING.into(),
        kind: SourceKind::Builtin,
        binding: ROUTING_BINDING.into(),
        scope: "project".into(),
        purpose: "Decide how strong a model each task needs and which agents may take it".into(),
        judgment_purpose: Purpose::RoutingClassification,
        commands,
        events,
        capabilities: BTreeSet::new(),
        facts: vec![ROUTING_OPTIONS.into()],
        // Child sources are persisted separately when this document is compiled.
        callees: Vec::new(),
        revision: 0,
    };
    // What those commands need, the reconciliation of the judgment included.
    let registry = crate::request::pinned_catalog(&record).expect("the routing catalog parses");
    record.capabilities = draft::retain_registry(&registry, &record.commands, &record.events)
        .map(|(_, capabilities)| capabilities)
        .unwrap_or_default();
    record
}

/// The record of the `delivery` source: on `aq.work.result_ready` it reads
/// the task and its result (`work.read` of catalog 2.9.0: the result facts of
/// 2.3.0, the task's acceptance criteria, the result's conclusion and the head
/// whose checks failed) and
/// settles it with the delivery commands of catalog 2.3.0: publish,
/// open a pull request, wait for checks, merge, complete, return or hold, and
/// with `branch.renumber_migrations`. It
/// may ask a structured judgment (`judgment.assess`), for example whether a
/// result that changed nothing meets the task; whether and when to ask is the
/// document's. Its judgments run as playbook calls, bounded by the budget the
/// playbook gives and internal work's caps.
/// Its scope is `project`, the only scope the catalog's contracts have; that
/// one document serves every project is the namespace's `installation_routing`
/// (see `routing()`). It is authored against catalog 2.14.0
/// ([`crate::request::pinned_catalog`]). The document is the only thing it
/// reads besides the task: Settings offers no fact provider to it, and the
/// numbers it uses (returns allowed, check wait) are the document's own words.
///
/// `environments` is whether the engine's namespace serves the environment
/// commands (catalog 2.5.0, spec 0017): only then does the record ask them.
/// A build with `project_environments` may still run a Host10 namespace,
/// whose grants refuse them.
pub fn delivery(environments: bool) -> SourceRecord {
    let names =
        |items: &[&str]| -> BTreeSet<String> { items.iter().map(|s| s.to_string()).collect() };
    #[allow(unused_mut)]
    let mut commands = names(&[
        "work.read",
        "judgment.assess",
        "work.complete",
        "work.return",
        "work.hold",
        "supervisor.notify",
        "main.sync",
        "branch.publish",
        "pull_request.open",
        "pull_request.await_checks",
        "pull_request.merge",
        "pull_request.close",
        // Catalog 2.10.0 (task e8fd200b).
        "branch.renumber_migrations",
        // Catalog 2.14.0 (P36).
        "pull_request.rerun_checks",
    ]);
    #[allow(unused_mut)]
    let mut events = names(&["aq.work.result_ready"]);
    // Spec 0017 §6.3-6.4: build and admit environments, and rebuild on a new
    // base (`aq.environment.completed` comes with the commands).
    #[cfg(feature = "project_environments")]
    if environments {
        commands.extend(names(&["environment.build", "environment.admit"]));
        events.extend(names(&["aq.environment.base_changed"]));
    }
    let mut record = SourceRecord {
        id: DELIVERY.into(),
        kind: SourceKind::Builtin,
        binding: DELIVERY_BINDING.into(),
        scope: "project".into(),
        purpose: "Decide what happens to a task's result: deliver it, send it back or hold it"
            .into(),
        judgment_purpose: Purpose::PlaybookCall,
        commands,
        events,
        capabilities: BTreeSet::new(),
        facts: vec![],
        // Child sources are persisted separately when this document is compiled.
        callees: Vec::new(),
        revision: 0,
    };
    #[cfg(not(feature = "project_environments"))]
    let _ = environments;
    let registry = crate::request::pinned_catalog(&record).expect("the delivery catalog parses");
    record.capabilities = draft::retain_registry(&registry, &record.commands, &record.events)
        .map(|(_, capabilities)| capabilities)
        .unwrap_or_default();
    record
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_playbooks_compiler::docs;

    #[test]
    fn the_routing_record_may_do_what_routing_needs_and_no_more() {
        let record = routing();
        let capabilities: Vec<&str> = record.capabilities.iter().map(String::as_str).collect();
        assert_eq!(
            capabilities,
            [
                "judgment.assess",
                "operation.get",
                "work.read",
                "work.route",
                "work.unroutable"
            ]
        );
        assert_eq!(
            (record.scope.as_str(), record.binding.as_str()),
            ("project", "aq.routing")
        );
        // The catalog renders for it, so a workspace can be built.
        docs::catalog(&record.commands, &record.events).unwrap();
    }

    /// Whatever the build: a Host10 namespace refuses the environment commands.
    #[test]
    fn the_delivery_record_may_settle_a_result_and_no_more() {
        let record = delivery(false);
        assert_eq!(
            (
                record.id.as_str(),
                record.binding.as_str(),
                record.scope.as_str()
            ),
            ("delivery", "aq.delivery", "project")
        );
        assert_eq!(record.kind, SourceKind::Builtin);
        assert_eq!(
            record.events.iter().map(String::as_str).collect::<Vec<_>>(),
            ["aq.work.result_ready"]
        );
        let commands: Vec<&str> = record.commands.iter().map(String::as_str).collect();
        assert_eq!(
            commands,
            [
                "branch.publish",
                "branch.renumber_migrations",
                "judgment.assess",
                "main.sync",
                "pull_request.await_checks",
                "pull_request.close",
                "pull_request.merge",
                "pull_request.open",
                "pull_request.rerun_checks",
                "supervisor.notify",
                "work.complete",
                "work.hold",
                "work.read",
                "work.return"
            ]
        );
        // Each command is covered by its capability, and nothing routes; the
        // judgment's reconciliation comes with it, billed as a playbook call.
        for command in &record.commands {
            assert!(record.capabilities.contains(command), "{command}");
        }
        assert!(record.capabilities.contains("operation.get"));
        assert!(!record.capabilities.contains("work.route"));
        assert_eq!(record.judgment_purpose, Purpose::PlaybookCall);
        assert!(record.facts.is_empty());
        // It is authored against catalog 2.14.0: 2.3.0 with the work.read
        // whose facts add the acceptance criteria, the result's conclusion,
        // the head whose checks failed, what the agent said, whether its
        // task has new input and its check runs, the renumbering command and
        // the rerun of failed checks.
        let catalog = crate::request::pinned_catalog(&record).unwrap();
        assert_eq!(catalog.commands["work.read"].version, "2.14.0");
        assert_eq!(
            catalog.commands["branch.renumber_migrations"].version,
            "1.0.0"
        );
        assert!(catalog.events.contains_key("aq.work.result_ready"));
        let v2_3: aq_playbooks_model::Registry =
            serde_json::from_str(docs::CATALOG_2_3_REGISTRY).unwrap();
        #[cfg(feature = "scoped_playbooks")]
        let v2_3 = aq_playbook_host::project_facts::extend(v2_3);
        for (name, contract) in &v2_3.commands {
            assert_eq!(
                ["work.read", "work.return", "work.hold"].contains(&name.as_str()),
                &catalog.commands[name] != contract,
                "{name}"
            );
        }
        assert_eq!(catalog.events, v2_3.events);
        let workspace = crate::request::workspace_files(
            &record,
            crate::request::WorkspaceSource {
                markdown: "review",
                facts: &Default::default(),
                facts_version: "1",
            },
            &catalog,
            None,
        )
        .unwrap();
        for fact in [
            "review_approved",
            "review_changes_requested",
            "review_incomplete",
            "aq.work.result_ready",
            "`acceptance_criteria`",
            "`conclusion`",
            "`failed_checks_head`",
            "judgment.assess",
        ] {
            assert!(workspace["CATALOG.md"].contains(fact), "{fact}");
        }
        #[cfg(feature = "scoped_playbooks")]
        for note in [
            "Optional explanation of this hold",
            "project_facts",
            "required_checks",
            "project_facts.renumber_migrations",
            ".aq/prepare-versions.py",
            "original result's `head`",
        ] {
            assert!(workspace["CATALOG.md"].contains(note), "{note}");
        }
        // 2.2.0 does not know the event: it is not the catalog of this record.
        assert!(docs::catalog(&record.commands, &record.events).is_err());
    }

    /// The worked delivery example of catalog 2.3.0 seals as a playbook of
    /// this record, against catalog 2.9.0, with the record's scope, binding and
    /// abilities (`project` is the one scope the contracts allow).
    #[test]
    fn the_delivery_example_seals_as_the_delivery_record() {
        const DIR: &str = "../../vendor/aq-playbooks-e8b8241f/contracts/aq-host-2.3.0/examples/deliver-by-playbook";
        let read = |name: &str| {
            std::fs::read_to_string(format!("{}/{DIR}/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
        };
        let record = delivery(false);
        let catalog = crate::request::pinned_catalog(&record).unwrap();
        let ws = draft::Workspace {
            markdown: read("source.md"),
            record: crate::request::engine_record(&record, "settings-1"),
            catalog: crate::request::catalog_for(&record, &catalog).unwrap(),
            facts: serde_json::from_str(&read("facts.json")).unwrap(),
            draft: serde_json::from_str(&read("draft.json")).unwrap(),
        };
        let artifact = draft::seal(&ws).unwrap_or_else(|faults| panic!("{faults:?}"));
        let playbook = &artifact.content.playbook;
        assert_eq!(
            (playbook.id.as_str(), playbook.scope.as_str()),
            ("aq.delivery", "project")
        );
        assert!(
            playbook
                .required_capabilities
                .is_subset(&record.capabilities)
        );
    }

    /// Task c05530d6: the failed-checks-head rule's `draft.json` steps, as
    /// `docs/implementation/delivery-checks-head-rule.md` gives them, spliced
    /// into the published delivery example before its `branch.publish`, pass
    /// the authoring check (what `aq-playbooks check` runs) and seal against
    /// the delivery record's catalog 2.9.0, and the document's cases run as
    /// written. Catalog 2.8.0 has no such fact, and its `checks_head` cannot be
    /// referenced through the nullable `pull_request`.
    #[test]
    fn the_failed_checks_head_rule_checks_on_catalog_2_9_0() {
        use serde_json::{Value, json};
        let root = env!("CARGO_MANIFEST_DIR");
        let doc = std::fs::read_to_string(format!(
            "{root}/../../docs/implementation/delivery-checks-head-rule.md"
        ))
        .unwrap();
        let fenced = |open: &str, close: &str| {
            let at = doc.find(open).unwrap() + open.len();
            doc[at..at + doc[at..].find(close).unwrap()].to_owned()
        };
        let steps: serde_json::Map<String, Value> =
            serde_json::from_str(&fenced("\n```json\n", "\n```\n")).unwrap();
        let rule = fenced("\n````markdown\n", "\n````\n");
        assert!(rule.contains("failed_checks_head") && !rule.contains("pull_request."));
        const DIR: &str = "../../vendor/aq-playbooks-e8b8241f/contracts/aq-host-2.3.0/examples/deliver-by-playbook";
        let read = |name: &str| std::fs::read_to_string(format!("{root}/{DIR}/{name}")).unwrap();
        let mut draft: Value = serde_json::from_str(&read("draft.json")).unwrap();
        assert_eq!(draft["steps"]["read"]["edges"]["observed"], "publish");
        draft["steps"]["read"]["edges"]["observed"] = json!("failed_head");
        draft["steps"]
            .as_object_mut()
            .unwrap()
            .extend(steps.clone());
        let record = delivery(false);
        let catalog = crate::request::pinned_catalog(&record).unwrap();
        assert_eq!(catalog.commands["work.read"].version, "2.14.0");
        let markdown = format!("{}\n{rule}\n", read("source.md"));
        let facts: std::collections::BTreeMap<String, Value> =
            serde_json::from_str(&read("facts.json")).unwrap();
        let workspace = |catalog: &aq_playbooks_model::Registry, draft: &Value| draft::Workspace {
            markdown: markdown.clone(),
            record: crate::request::engine_record(&record, "settings-1"),
            catalog: crate::request::catalog_for(&record, catalog).unwrap(),
            facts: facts.clone(),
            draft: draft.clone(),
        };
        let faults = draft::check(&workspace(&catalog, &draft));
        assert!(faults.is_empty(), "{faults:?}");
        draft::seal(&workspace(&catalog, &draft)).unwrap_or_else(|f| panic!("{f:?}"));
        // The same draft does not check against catalog 2.8.0, which has no
        // failed_checks_head...
        let v2_8: aq_playbooks_model::Registry = serde_json::from_str(include_str!(
            "../../../vendor/aq-host-catalog-2.8.0/registry.json"
        ))
        .unwrap();
        let mut v2_8_catalog = catalog.clone();
        v2_8_catalog
            .commands
            .insert("work.read".into(), v2_8.commands["work.read"].clone());
        let faults = draft::check(&workspace(&v2_8_catalog, &draft));
        assert!(
            format!("{faults:?}").contains("failed_checks_head"),
            "{faults:?}"
        );
        // ...and 2.8.0's checks_head cannot be read through pull_request.
        let mut nullable = draft.clone();
        nullable["steps"]["failed_head"]["op"]["predicate"] = json!({"op": "eq",
            "left": {"op": "ref", "root": "facts_of", "path": ["facts", "head"]},
            "right": {"op": "ref", "root": "facts_of",
                "path": ["facts", "pull_request", "checks_head"]}});
        let faults = draft::check(&workspace(&v2_8_catalog, &nullable));
        assert!(format!("{faults:?}").contains("may be null"), "{faults:?}");

        // The document's cases (and three more the engine requires) run.
        let failed_head = format!("4fb76495{}", "0".repeat(32));
        let new_head = format!("5a1c0000{}", "0".repeat(32));
        let read_returns = |outcome: &str, head: &str, failed: &str, checks: &str| {
            let pull_request = json!({"number": 134, "url": "https://example.test/pr/134",
                "state": "open", "mergeable": "mergeable",
                "checks": {"state": checks, "failed": if checks == "failed" { json!(["tests"]) } else { json!([]) }},
                "checks_head": failed_head});
            json!([{"outcome": "observed", "output": {
                "reference": "task-1@3", "subject": {"id": "task-1", "revision": 3},
                "facts": {"kind": "", "title": "Verify the install guide",
                    "description": "Check the guide.", "origin": "owner", "level_hint": "",
                    "charged_failures": 0, "ended_attempts": 0, "route": "router",
                    "outcome": outcome, "changed": true, "branch": "aq/task-1",
                    "head": head, "base": "a1", "main_head": "a1", "returns": 0,
                    "pull_request": pull_request, "acceptance_criteria": "It runs.",
                    "conclusion": "Outcome: done", "failed_checks_head": failed,
                    "milestone_handin_complete": true, "stated_outcome": "done",
                    "agent_turns": 3, "input_revision": "r1",
                    "attempt_input_revision": "r1", "pending_question": false,
                    "check_runs": 0, "checks_log": ""}}}])
        };
        let read_call = json!({"command": "work.read",
            "input": {"subject": {"id": "task-1", "revision": 3}}});
        let publish_call = json!({"command": "branch.publish", "input": {"task": "task-1"}});
        let refused = json!([{"outcome": "refused", "output": {"reason": "unreachable"},
            "at_once": true}]);
        let text = &steps["failed_head_notify"]["op"]["input"]["fields"]["text"]["value"];
        let case = |name: &str, returns: Value, outcome: &str, calls: Vec<Value>| {
            serde_json::from_value::<aq_playbooks_simulation::cases::Case>(json!({
                "name": name, "situation": name,
                "start": {"kind": "event", "event": "aq.work.result_ready", "payload": {
                    "task_id": "task-1", "project_id": "project-1", "attempt_id": "attempt-1",
                    "result_id": "result-1", "version": 3}},
                "returns": returns, "expect": {"outcome": outcome, "calls": calls}}))
            .unwrap()
        };
        let published = |name: &str, outcome: &str, head: &str, failed: &str, checks: &str| {
            case(
                name,
                json!({"work.read": read_returns(outcome, head, failed, checks),
                    "branch.publish": refused}),
                "failed",
                vec![read_call.clone(), publish_call.clone()],
            )
        };
        let cases = vec![
            case(
                "same_failed_head_is_held",
                json!({"work.read": read_returns("success", &failed_head, &failed_head, "failed"),
                    "work.hold": [{"outcome": "held", "output": {}}],
                    "supervisor.notify": [{"outcome": "sent", "output": {}}]}),
                "held",
                vec![
                    read_call.clone(),
                    json!({"command": "work.hold", "input": {"task": "task-1",
                        "result_id": "result-1", "reason": "returns_exhausted"}}),
                    json!({"command": "supervisor.notify", "input": {"project": "project-1",
                        "identity": "result-1", "text": text}}),
                ],
            ),
            published(
                "a_new_head_is_published",
                "success",
                &new_head,
                &failed_head,
                "failed",
            ),
            published(
                "passed_checks_are_published",
                "success",
                &failed_head,
                "",
                "passed",
            ),
            published(
                "a_failed_outcome_is_not_this_rule",
                "failed",
                &failed_head,
                &failed_head,
                "failed",
            ),
            published("no_head_is_not_a_failed_head", "success", "", "", "failed"),
        ];
        let inputs = crate::Inputs {
            grant_capabilities: record.capabilities.clone(),
            catalog,
            record: record.clone(),
            markdown: markdown.clone(),
            facts: facts.clone(),
            facts_version: "settings-1".into(),
            previous: None,
            previous_cases: vec![],
        };
        let saved = crate::check_saved(&draft, &cases, &inputs, &Default::default())
            .unwrap_or_else(|refusal| panic!("{refusal:?}"));
        assert_eq!(saved.artifact.content.playbook.id.as_str(), "aq.delivery");
    }

    /// Task e8fd200b: the migration renumber rule's `draft.json` steps, as
    /// `docs/implementation/delivery-migration-renumber-rule.md` gives them,
    /// spliced into the published delivery example with its two edge changes,
    /// pass the authoring check and seal against the delivery record's
    /// catalog 2.10.0 (2.9.0 has no `branch.renumber_migrations`), and the
    /// document's six cases run as written.
    #[test]
    fn the_migration_renumber_rule_checks_on_catalog_2_10_0() {
        use serde_json::{Value, json};
        let root = env!("CARGO_MANIFEST_DIR");
        let doc = std::fs::read_to_string(format!(
            "{root}/../../docs/implementation/delivery-migration-renumber-rule.md"
        ))
        .unwrap();
        let fenced = |open: &str, close: &str| {
            let at = doc.find(open).unwrap() + open.len();
            doc[at..at + doc[at..].find(close).unwrap()].to_owned()
        };
        let steps: serde_json::Map<String, Value> =
            serde_json::from_str(&fenced("\n```json\n", "\n```\n")).unwrap();
        let rule = fenced("\n````markdown\n", "\n````\n");
        assert!(rule.contains("branch.renumber_migrations") && rule.contains("merge_conflict"));
        const DIR: &str = "../../vendor/aq-playbooks-e8b8241f/contracts/aq-host-2.3.0/examples/deliver-by-playbook";
        let read = |name: &str| std::fs::read_to_string(format!("{root}/{DIR}/{name}")).unwrap();
        let mut draft: Value = serde_json::from_str(&read("draft.json")).unwrap();
        // The two changes the document names.
        assert_eq!(draft["steps"]["passed"]["edges"]["false"], "may_return");
        draft["steps"]["passed"]["edges"]["false"] = json!("renumber_checks");
        assert_eq!(
            draft["steps"]["await_merge"]["edges"]["completed"],
            "complete"
        );
        draft["steps"]["await_merge"]["edges"]["completed"] = json!("merged_or_renumber");
        draft["steps"]["await_merge"]["op"]["accepted_outcomes"] = json!(["merged", "conflict"]);
        draft["steps"]
            .as_object_mut()
            .unwrap()
            .extend(steps.clone());
        let record = delivery(false);
        let catalog = crate::request::pinned_catalog(&record).unwrap();
        assert_eq!(
            catalog.commands["branch.renumber_migrations"].version,
            "1.0.0"
        );
        let markdown = format!("{}\n{rule}\n", read("source.md"));
        let facts: std::collections::BTreeMap<String, Value> =
            serde_json::from_str(&read("facts.json")).unwrap();
        let workspace = |catalog: &aq_playbooks_model::Registry| draft::Workspace {
            markdown: markdown.clone(),
            record: crate::request::engine_record(&record, "settings-1"),
            catalog: crate::request::catalog_for(&record, catalog).unwrap(),
            facts: facts.clone(),
            draft: draft.clone(),
        };
        let faults = draft::check(&workspace(&catalog));
        assert!(faults.is_empty(), "{faults:?}");
        draft::seal(&workspace(&catalog)).unwrap_or_else(|f| panic!("{f:?}"));
        // Catalog 2.9.0 has no such command: the record cannot be authored on it.
        let v2_9 = crate::request::catalog_2_9().unwrap();
        let refused = crate::request::catalog_for(&record, &v2_9).unwrap_err();
        assert!(
            format!("{refused:?}").contains("branch.renumber_migrations"),
            "{refused:?}"
        );

        let head = format!("4fb76495{}", "0".repeat(32));
        let renumbered = format!("5a1c0000{}", "0".repeat(32));
        let task = json!({"task": "task-1"});
        let call = |command: &str, input: Value| json!({"command": command, "input": input});
        let answer = |outcome: &str, output: Value| json!({"outcome": outcome, "output": output});
        let observed = json!([{"outcome": "observed", "output": {
            "reference": "task-1@3", "subject": {"id": "task-1", "revision": 3},
            "facts": {"kind": "", "title": "Add a column", "description": "Add it.",
                "origin": "owner", "level_hint": "", "charged_failures": 0,
                "ended_attempts": 0, "route": "router", "outcome": "success",
                "changed": true, "branch": "aq/task-1", "head": head, "base": "a1",
                "main_head": "a1", "returns": 0, "pull_request": null,
                "acceptance_criteria": "It migrates.", "conclusion": "Outcome: done",
                "failed_checks_head": "",
                    "milestone_handin_complete": true, "stated_outcome": "done",
                    "agent_turns": 3, "input_revision": "r1",
                    "attempt_input_revision": "r1", "pending_question": false,
                    "check_runs": 0, "checks_log": ""}}}]);
        let checks = call(
            "pull_request.await_checks",
            json!({"task": "task-1", "deadline_ms": 1_800_000}),
        );
        let merge = call(
            "pull_request.merge",
            json!({"task": "task-1", "method": "squash", "expected_head_sha": head}),
        );
        let renumber = call("branch.renumber_migrations", task.clone());
        let before = [
            call(
                "work.read",
                json!({"subject": {"id": "task-1", "revision": 3}}),
            ),
            call("branch.publish", task.clone()),
            call("pull_request.open", task.clone()),
            checks.clone(),
        ];
        let complete = call(
            "work.complete",
            json!({"task": "task-1", "result_id": "result-1"}),
        );
        let returned = |reason: &str| {
            call(
                "work.return",
                json!({"task": "task-1", "result_id": "result-1", "reason": reason,
                    "update_from_main": true}),
            )
        };
        let case = |name: &str, answers: Value, outcome: &str, after: Vec<Value>| {
            let mut returns = json!({
                "work.read": observed,
                "branch.publish": [answer("published", json!({"head": head}))],
                "pull_request.open": [answer("opened",
                    json!({"number": 134, "url": "https://example.test/pr/134"}))],
            });
            let last = match outcome {
                "delivered" => ("work.complete", answer("completed", json!({}))),
                _ => ("work.return", answer("returned", json!({}))),
            };
            returns[last.0] = json!([last.1]);
            returns
                .as_object_mut()
                .unwrap()
                .extend(answers.as_object().unwrap().clone());
            let calls: Vec<Value> = before.iter().cloned().chain(after).collect();
            serde_json::from_value::<aq_playbooks_simulation::cases::Case>(json!({
                "name": name, "situation": name,
                "start": {"kind": "event", "event": "aq.work.result_ready", "payload": {
                    "task_id": "task-1", "project_id": "project-1", "attempt_id": "attempt-1",
                    "result_id": "result-1", "version": 3}},
                "returns": returns, "expect": {"outcome": outcome, "calls": calls}}))
            .unwrap()
        };
        let passed = || answer("passed", json!({}));
        let failed = || answer("failed", json!({"names": ["fmt and clippy"]}));
        let published = answer("published", json!({"head": renumbered}));
        let cases = vec![
            case(
                "the_second_of_two_results_adding_the_same_migration_is_renumbered_and_merged",
                json!({"pull_request.await_checks": [passed(), passed()],
                    "pull_request.merge": [answer("conflict", json!({})), answer("merged", json!({}))],
                    "branch.renumber_migrations": [published.clone()]}),
                "delivered",
                vec![
                    merge.clone(),
                    renumber.clone(),
                    checks.clone(),
                    merge.clone(),
                    complete.clone(),
                ],
            ),
            case(
                "checks_failed_by_the_clash_are_renumbered_and_merged",
                json!({"pull_request.await_checks": [failed(), passed()],
                    "pull_request.merge": [answer("merged", json!({}))],
                    "branch.renumber_migrations": [published.clone()]}),
                "delivered",
                vec![renumber.clone(), checks.clone(), merge.clone(), complete],
            ),
            case(
                "a_real_content_conflict_is_still_returned",
                json!({"pull_request.await_checks": [passed()],
                    "pull_request.merge": [answer("conflict", json!({}))],
                    "branch.renumber_migrations": [answer("conflict", json!({}))]}),
                "returned",
                vec![merge.clone(), renumber.clone(), returned("merge_conflict")],
            ),
            case(
                "a_renumbered_head_whose_checks_fail_is_returned_for_failed_checks",
                json!({"pull_request.await_checks": [passed(), failed()],
                    "pull_request.merge": [answer("conflict", json!({}))],
                    "branch.renumber_migrations": [published.clone()]}),
                "returned",
                vec![
                    merge.clone(),
                    renumber.clone(),
                    checks.clone(),
                    returned("checks_failed"),
                ],
            ),
            case(
                "a_second_merge_conflict_after_renumbering_is_returned",
                json!({"pull_request.await_checks": [passed(), passed()],
                    "pull_request.merge": [answer("conflict", json!({})), answer("conflict", json!({}))],
                    "branch.renumber_migrations": [published.clone()]}),
                "returned",
                vec![
                    merge.clone(),
                    renumber.clone(),
                    checks.clone(),
                    merge.clone(),
                    returned("merge_conflict"),
                ],
            ),
            case(
                "failed_checks_renumbering_cannot_help_are_returned_as_before",
                json!({"pull_request.await_checks": [failed()],
                    "branch.renumber_migrations": [passed()]}),
                "returned",
                vec![renumber, returned("checks_failed")],
            ),
        ];
        let inputs = crate::Inputs {
            grant_capabilities: record.capabilities.clone(),
            catalog,
            record: record.clone(),
            markdown: markdown.clone(),
            facts: facts.clone(),
            facts_version: "settings-1".into(),
            previous: None,
            previous_cases: vec![],
        };
        let saved = crate::check_saved(&draft, &cases, &inputs, &Default::default())
            .unwrap_or_else(|refusal| panic!("{refusal:?}"));
        assert_eq!(saved.artifact.content.playbook.id.as_str(), "aq.delivery");
        assert!(
            saved
                .artifact
                .content
                .playbook
                .required_capabilities
                .contains("branch.renumber_migrations")
        );
    }

    /// Incident 2026-11-29 (#366, #368): the merge-queue checks rule's
    /// `draft.json` steps, as
    /// `docs/implementation/delivery-merge-queue-checks-rule.md` gives them,
    /// spliced into the published delivery example, check and seal against
    /// catalog 2.10.0. A merge the queue removed for failed checks answers
    /// `conflict`, and the reread's `failed_checks_head` sends it back as
    /// `checks_failed`; a real conflict records none and stays `merge_conflict`.
    #[test]
    fn the_merge_queue_checks_rule_checks_on_catalog_2_10_0() {
        use serde_json::{Value, json};
        let root = env!("CARGO_MANIFEST_DIR");
        let doc = std::fs::read_to_string(format!(
            "{root}/../../docs/implementation/delivery-merge-queue-checks-rule.md"
        ))
        .unwrap();
        let fenced = |open: &str, close: &str| {
            let at = doc.find(open).unwrap() + open.len();
            doc[at..at + doc[at..].find(close).unwrap()].to_owned()
        };
        let steps: serde_json::Map<String, Value> =
            serde_json::from_str(&fenced("\n```json\n", "\n```\n")).unwrap();
        let rule = fenced("\n````markdown\n", "\n````\n");
        assert!(rule.contains("failed_checks_head") && rule.contains("merge_conflict"));
        const DIR: &str = "../../vendor/aq-playbooks-e8b8241f/contracts/aq-host-2.3.0/examples/deliver-by-playbook";
        let read = |name: &str| std::fs::read_to_string(format!("{root}/{DIR}/{name}")).unwrap();
        let mut draft: Value = serde_json::from_str(&read("draft.json")).unwrap();
        // The change the document names: a conflicting merge is not parked.
        let await_merge = &mut draft["steps"]["await_merge"];
        assert_eq!(await_merge["edges"]["completed"], "complete");
        await_merge["edges"]["completed"] = json!("merged_or_reread");
        await_merge["op"]["accepted_outcomes"] = json!(["merged", "conflict"]);
        draft["steps"].as_object_mut().unwrap().extend(steps);
        let record = delivery(false);
        let catalog = crate::request::pinned_catalog(&record).unwrap();
        let markdown = format!("{}\n{rule}\n", read("source.md"));
        let facts: std::collections::BTreeMap<String, Value> =
            serde_json::from_str(&read("facts.json")).unwrap();

        let head = format!("4fb76495{}", "0".repeat(32));
        let facts_with = |failed_checks_head: &str| {
            json!({"outcome": "observed", "output": {
                "reference": "task-1@3", "subject": {"id": "task-1", "revision": 3},
                "facts": {"kind": "", "title": "Add a route", "description": "Add it.",
                    "origin": "owner", "level_hint": "", "charged_failures": 0,
                    "ended_attempts": 0, "route": "router", "outcome": "success",
                    "changed": true, "branch": "aq/task-1", "head": head, "base": "a1",
                    "main_head": "a1", "returns": 0, "pull_request": null,
                    "acceptance_criteria": "It routes.", "conclusion": "Outcome: done",
                    "failed_checks_head": failed_checks_head,
                    "milestone_handin_complete": true, "stated_outcome": "done",
                    "agent_turns": 3, "input_revision": "r1",
                    "attempt_input_revision": "r1", "pending_question": false,
                    "check_runs": 0, "checks_log": ""}}})
        };
        let call = |command: &str, input: Value| json!({"command": command, "input": input});
        let answer = |outcome: &str| json!({"outcome": outcome, "output": {}});
        let task = json!({"task": "task-1"});
        let reread = call(
            "work.read",
            json!({"subject": {"id": "task-1", "revision": 3}}),
        );
        let before_merge = [
            reread.clone(),
            call("branch.publish", task.clone()),
            call("pull_request.open", task.clone()),
            call(
                "pull_request.await_checks",
                json!({"task": "task-1", "deadline_ms": 1_800_000}),
            ),
        ];
        let merge = call(
            "pull_request.merge",
            json!({"task": "task-1", "method": "squash", "expected_head_sha": head}),
        );
        let returned = |reason: &str| {
            call(
                "work.return",
                json!({"task": "task-1", "result_id": "result-1",
                "reason": reason, "update_from_main": true}),
            )
        };
        // The checks' and the merge's answers, and the reread's, if any.
        let case = |name: &str,
                    (checks, merged): (&str, &str),
                    reread_answer: Option<Value>,
                    outcome: &str,
                    after: Vec<Value>| {
            let mut reads = vec![facts_with("")];
            reads.extend(reread_answer);
            let last = match outcome {
                "delivered" => ("work.complete", answer("completed")),
                _ => ("work.return", answer("returned")),
            };
            let mut returns = json!({
            "work.read": reads,
            "branch.publish": [{"outcome": "published", "output": {"head": head}}],
            "pull_request.open": [{"outcome": "opened",
                "output": {"number": 134, "url": "https://example.test/pr/134"}}],
            "pull_request.await_checks": [match checks {
                "failed" => json!({"outcome": "failed", "output": {"names": ["unit"]}}),
                _ => answer(checks),
            }]});
            if checks == "passed" {
                returns["pull_request.merge"] = json!([answer(merged)]);
            }
            returns[last.0] = json!([last.1]);
            let calls: Vec<Value> = before_merge.iter().cloned().chain(after).collect();
            serde_json::from_value::<aq_playbooks_simulation::cases::Case>(json!({
                "name": name, "situation": name,
                "start": {"kind": "event", "event": "aq.work.result_ready", "payload": {
                    "task_id": "task-1", "project_id": "project-1", "attempt_id": "attempt-1",
                    "result_id": "result-1", "version": 3}},
                "returns": returns, "expect": {"outcome": outcome, "calls": calls}}))
            .unwrap()
        };
        let refused = json!({"outcome": "refused", "output": {"reason": "unknown_task",
            "reference": "task-1@3", "subject": {"id": "task-1", "revision": 3}}});
        let complete = call(
            "work.complete",
            json!({"task": "task-1", "result_id": "result-1"}),
        );
        let cases = vec![
            case(
                "a_failed_merge_group_is_returned_for_failed_checks",
                ("passed", "conflict"),
                Some(facts_with(&head)),
                "returned",
                vec![merge.clone(), reread.clone(), returned("checks_failed")],
            ),
            case(
                "a_real_conflict_is_still_returned_as_a_merge_conflict",
                ("passed", "conflict"),
                Some(facts_with("")),
                "returned",
                vec![merge.clone(), reread.clone(), returned("merge_conflict")],
            ),
            case(
                "a_refused_reread_returns_a_merge_conflict",
                ("passed", "conflict"),
                Some(refused),
                "returned",
                vec![merge.clone(), reread.clone(), returned("merge_conflict")],
            ),
            case(
                "a_merged_pull_request_completes_without_a_reread",
                ("passed", "merged"),
                None,
                "delivered",
                vec![merge, complete],
            ),
            case(
                "failed_pull_request_checks_are_returned_as_before",
                ("failed", ""),
                None,
                "returned",
                vec![returned("checks_failed")],
            ),
        ];
        let inputs = crate::Inputs {
            grant_capabilities: record.capabilities.clone(),
            catalog,
            record: record.clone(),
            markdown,
            facts,
            facts_version: "settings-1".into(),
            previous: None,
            previous_cases: vec![],
        };
        let saved = crate::check_saved(&draft, &cases, &inputs, &Default::default())
            .unwrap_or_else(|refusal| panic!("{refusal:?}"));
        assert_eq!(saved.artifact.content.playbook.id.as_str(), "aq.delivery");
    }

    /// Spec 0017: catalog 2.5.0 adds the environment commands and the base
    /// event, and keeps every 2.10.0 contract the record used.
    #[cfg(feature = "project_environments")]
    #[test]
    fn the_delivery_record_builds_and_admits_environments_on_catalog_2_5_0() {
        let record = delivery(true);
        let commands: Vec<&str> = record.commands.iter().map(String::as_str).collect();
        assert_eq!(
            commands,
            [
                "branch.publish",
                "branch.renumber_migrations",
                "environment.admit",
                "environment.build",
                "judgment.assess",
                "main.sync",
                "pull_request.await_checks",
                "pull_request.close",
                "pull_request.merge",
                "pull_request.open",
                "pull_request.rerun_checks",
                "supervisor.notify",
                "work.complete",
                "work.hold",
                "work.read",
                "work.return"
            ]
        );
        let events: Vec<&str> = record.events.iter().map(String::as_str).collect();
        assert_eq!(
            events,
            ["aq.environment.base_changed", "aq.work.result_ready"]
        );
        for command in &record.commands {
            assert!(record.capabilities.contains(command), "{command}");
        }
        assert!(!record.capabilities.contains("work.route"));
        let catalog = crate::request::pinned_catalog(&record).unwrap();
        let v2_14 = crate::request::catalog_2_14().unwrap();
        #[cfg(feature = "scoped_playbooks")]
        let v2_14 = aq_playbook_host::project_facts::extend(v2_14);
        let v2_5: aq_playbooks_model::Registry =
            serde_json::from_str(crate::request::CATALOG_2_5_REGISTRY).unwrap();
        for name in &record.commands {
            let expected = (v2_14.commands.get(name).filter(|c| {
                matches!(c.version.as_str(), "2.13.0" | "2.14.0")
                    || matches!(
                        name.as_str(),
                        "branch.renumber_migrations" | "pull_request.rerun_checks"
                    )
            }))
            .unwrap_or_else(|| &v2_5.commands[name]);
            assert_eq!(&catalog.commands[name], expected, "{name}");
        }
        let kept = crate::request::catalog_for(&record, &catalog).unwrap();
        assert!(kept.events.contains_key("aq.environment.completed"));
        assert!(kept.events.contains_key("aq.delivery.completed"));
        let workspace = crate::request::workspace_files(
            &record,
            crate::request::WorkspaceSource {
                markdown: "review",
                facts: &Default::default(),
                facts_version: "1",
            },
            &catalog,
            None,
        )
        .unwrap();
        let notes = &workspace["CATALOG.md"];
        for name in [
            "environment.build",
            "aq.environment.base_changed",
            "review_approved",
            "`conclusion`",
        ] {
            assert!(notes.contains(name), "{name}");
        }
    }

    /// Spec 0017 §5.4: the routing record is authored against catalog 2.5.0,
    /// whose `work.read` gives needs and environments and whose `work.route`
    /// takes the chosen environment; its other commands are 2.2.0's.
    #[cfg(feature = "project_environments")]
    #[test]
    fn the_routing_record_chooses_environments_on_catalog_2_5_0() {
        let record = routing();
        let catalog = crate::request::pinned_catalog(&record).unwrap();
        let v2_2 = docs::catalog_registry();
        for name in &record.commands {
            let contract = &catalog.commands[name];
            match name.as_str() {
                "work.read" | "work.route" => assert_eq!(contract.version, "2.5.0"),
                _ => assert_eq!(contract, &v2_2.commands[name], "{name}"),
            }
        }
        let workspace = crate::request::workspace_files(
            &record,
            crate::request::WorkspaceSource {
                markdown: "route",
                facts: &Default::default(),
                facts_version: "1",
            },
            &catalog,
            None,
        )
        .unwrap();
        let notes = &workspace["CATALOG.md"];
        for name in ["default_environment", "environment", "judgment.assess"] {
            assert!(notes.contains(name), "{name}");
        }
        assert!(!notes.contains("environment.build"));
    }

    /// A Host10 routing namespace is offered the commands its host runs, the
    /// qualified work.route included, without the 2.5.0 environment.
    #[test]
    fn the_routing_record_on_a_host10_namespace_is_offered_what_the_host_runs() {
        let record = routing();
        let catalog = crate::request::host10_routing_catalog().unwrap();
        let host = crate::request::catalog_2_3().unwrap();
        for contract in catalog.commands.values() {
            assert!(
                aq_playbook_host::accepts_command(&host, contract),
                "{}",
                contract.name
            );
        }
        let workspace = crate::request::workspace_files(
            &record,
            crate::request::WorkspaceSource {
                markdown: "route",
                facts: &Default::default(),
                facts_version: "1",
            },
            &catalog,
            None,
        )
        .unwrap();
        let offered: aq_playbooks_model::Registry =
            serde_json::from_str(&workspace[draft::CATALOG_FILE]).unwrap();
        assert_eq!(
            &offered.commands["work.route"],
            aq_playbook_host::qualified_route::contract()
        );
        assert!(workspace["CATALOG.md"].contains("### `work.route` 1.2.0"));
        assert!(workspace["CATALOG.md"].contains("| `balancing` |"));
        assert!(!workspace["CATALOG.md"].contains("default_environment"));
    }

    #[cfg(all(feature = "scoped_playbooks", feature = "project_environments"))]
    #[test]
    fn scoped_host10_routing_compiles_against_the_runtime_catalog() {
        use crate::library::apply_catalog;
        use crate::request;
        let mut record = routing();
        let build = request::pinned_catalog(&record).unwrap();
        apply_catalog(&mut record, &build).unwrap();
        assert!(record.commands.contains("environment.build"));
        let host = request::host10_routing_catalog().unwrap();
        assert!(request::catalog_for(&record, &host).is_err());
        apply_catalog(&mut record, &host).unwrap();
        assert_eq!(record.commands, host.commands.keys().cloned().collect());
        assert_eq!(record.events, host.events.keys().cloned().collect());
        assert_eq!(record.kind, SourceKind::Builtin);
        assert!(!record.capabilities.contains("environment.build"));
        let (_, expected) =
            draft::retain_registry(&host, &record.commands, &record.events).unwrap();
        assert_eq!(record.capabilities, expected);
        let files = request::workspace_files(
            &record,
            request::WorkspaceSource {
                markdown: "Route ready work",
                facts: &Default::default(),
                facts_version: "1",
            },
            &host,
            None,
        )
        .unwrap();
        let catalog: aq_playbooks_model::Registry =
            serde_json::from_str(&files[draft::CATALOG_FILE]).unwrap();
        assert_eq!(catalog, host);
        assert!(!files["CATALOG.md"].contains("default_environment"));
    }

    /// The published routing example of spec 0017 §5.4 (vendored byte for
    /// byte) seals as a playbook of this record against its catalog, and its
    /// cases pass.
    #[cfg(feature = "project_environments")]
    #[test]
    fn the_route_to_environment_example_seals_as_the_routing_record() {
        let root = format!(
            "{}/../../vendor/aq-route-to-environment-613db7c",
            env!("CARGO_MANIFEST_DIR")
        );
        let read = |name: &str| std::fs::read_to_string(format!("{root}/{name}")).unwrap();
        let pin: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(format!("{root}-source.json")).unwrap())
                .unwrap();
        for file in pin["files"].as_array().unwrap() {
            let bytes =
                std::fs::read(format!("{root}/{}", file["path"].as_str().unwrap())).unwrap();
            assert_eq!(file["bytes"], bytes.len());
            let sha = <sha2::Sha256 as sha2::Digest>::digest(&bytes);
            assert_eq!(file["sha256"].as_str().unwrap(), format!("{sha:x}"));
        }
        let mut names: Vec<String> = std::fs::read_dir(format!("{root}/cases"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        let cases: Vec<_> = names
            .iter()
            .map(|name| serde_json::from_str(&read(&format!("cases/{name}"))).unwrap())
            .collect();
        assert_eq!(cases.len(), 8);
        let record = routing();
        let inputs = crate::Inputs {
            grant_capabilities: record.capabilities.clone(),
            catalog: crate::request::pinned_catalog(&record).unwrap(),
            record,
            markdown: read("source.md"),
            facts: serde_json::from_str(&read("facts.json")).unwrap(),
            facts_version: "settings-7".into(),
            previous: None,
            previous_cases: vec![],
        };
        let draft = serde_json::from_str(&read("draft.json")).unwrap();
        let saved = crate::check_saved(&draft, &cases, &inputs, &Default::default())
            .unwrap_or_else(|refusal| panic!("{refusal:?}"));
        assert_eq!(saved.artifact.content.playbook.id.as_str(), "aq.routing");
    }

    /// The published 2.5.0 delivery example seals as a playbook of this record.
    #[cfg(feature = "project_environments")]
    #[test]
    fn the_environment_delivery_example_seals_as_the_delivery_record() {
        const DIR: &str = "../../vendor/aq-host-catalog-2.5.0/examples/deliver-with-environments";
        let read = |name: &str| {
            std::fs::read_to_string(format!("{}/{DIR}/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
        };
        let record = delivery(true);
        let catalog = crate::request::pinned_catalog(&record).unwrap();
        let ws = draft::Workspace {
            markdown: read("source.md"),
            record: crate::request::engine_record(&record, "settings-1"),
            catalog: crate::request::catalog_for(&record, &catalog).unwrap(),
            facts: serde_json::from_str(&read("facts.json")).unwrap(),
            draft: serde_json::from_str(&read("draft.json")).unwrap(),
        };
        let artifact = draft::seal(&ws).unwrap_or_else(|faults| panic!("{faults:?}"));
        let playbook = &artifact.content.playbook;
        assert_eq!(playbook.id.as_str(), "aq.delivery");
        assert!(
            playbook
                .required_capabilities
                .is_subset(&record.capabilities)
        );
    }
}

#[cfg(test)]
mod milestone_tests {
    #[test]
    fn delivery_catalog_exposes_handin_fact_without_a_server_gate() {
        let catalog = crate::request::pinned_catalog(&super::delivery(false)).unwrap();
        let read = &catalog.commands["work.read"];
        assert_eq!(read.version, "2.14.0");
        let schema = serde_json::to_value(&read.outcomes["observed"]).unwrap();
        assert_eq!(
            schema["properties"]["facts"]["properties"]["milestone_handin_complete"]["type"],
            "boolean"
        );
    }
}
