use super::*;
use aq_settings::{Caller, Key};
use std::collections::BTreeMap;

#[test]
fn catalog_defaults_and_scope_access() {
    let project = Uuid::from_u128(1);
    let other = Uuid::from_u128(2);
    let defaults = [
        json!("delivery"),
        json!("routing"),
        json!(""),
        json!(""),
        Value::Null,
        json!(false),
        json!(3),
        json!(3),
        json!(3),
        json!(5),
        json!([]),
        json!([]),
        json!(600),
        json!(32),
        json!(4096),
    ];
    assert_eq!(PATTERNS.len(), defaults.len());
    for (pattern, default) in PATTERNS.iter().zip(defaults) {
        assert_eq!(default_value(pattern), default);
        let key = pattern.base(pattern.project_scoped().then_some(project));
        let parsed = Key::parse(&key).unwrap();
        assert!(aq_settings::resolve(PATTERNS, &key).is_some());
        for caller in [Caller::Owner, Caller::GlobalSupervisor] {
            let access = pattern.class.access(&parsed, caller);
            assert!(access.read && access.write);
        }
        let access = pattern
            .class
            .access(&parsed, Caller::ProjectSupervisor(project));
        assert_eq!(
            (access.read, access.write),
            (pattern.project_scoped(), pattern.project_scoped())
        );
        let access = pattern
            .class
            .access(&parsed, Caller::ProjectSupervisor(other));
        assert!(!access.read && !access.write);
    }
}

#[test]
fn required_checks_states_and_validation() {
    let pattern = &PATTERNS[4];
    let states = [Value::Null, json!([]), json!(["check", "deployment"])];
    for state in &states {
        assert!(validate_value(pattern, state, (0, 0)));
        assert_eq!(
            serde_json::from_str::<Value>(&state.to_string()).unwrap(),
            *state
        );
    }
    assert_ne!(states[0], states[1]);
    assert_ne!(states[1], states[2]);
    for bad in [json!(false), json!([1]), json!([""]), json!({})] {
        assert!(!validate_value(pattern, &bad, (0, 0)));
    }
    for bad in [json!(-1), json!(1.5), json!("3"), Value::Null] {
        assert!(!validate_value(&PATTERNS[6], &bad, (0, 0)));
    }
    assert!(validate_value(&PATTERNS[6], &json!(0), (0, 0)));
    for limit in &PATTERNS[8..10] {
        assert!(limit.key.ends_with("max_returns") || limit.key.ends_with("max_check_runs"));
        for good in [json!(0), json!(1), json!(7)] {
            assert!(validate_value(limit, &good, (0, 0)), "{}", limit.key);
        }
        for bad in [json!(-1), json!(1.5), json!("3"), Value::Null] {
            assert!(!validate_value(limit, &bad, (0, 0)), "{}", limit.key);
        }
    }
    assert!(!validate_value(&PATTERNS[5], &json!("false"), (0, 0)));
}

#[test]
fn sandbox_check_and_node_check_are_command_lists_held_to_the_two_settings() {
    // Two Settings: what agents run before handing back, and what gates a node.
    assert_eq!(PATTERNS[10].key, "project.<id>.sandbox_check");
    assert_eq!(PATTERNS[11].key, "project.<id>.node_check");
    for pattern in &PATTERNS[10..12] {
        assert_eq!(default_value(pattern), json!([]));
        bounded_command_list(pattern);
    }
    // The time a node gives the node check is a Setting; 0 switches it off.
    let limit = &PATTERNS[12];
    assert_eq!(limit.key, "project.<id>.node_check_limit_secs");
    for (value, good) in [
        (json!(0), true),
        (json!(30), true),
        (json!(-1), false),
        (json!("30"), false),
    ] {
        assert_eq!(validate_value(limit, &value, (0, 0)), good, "{value}");
    }
    // `sandbox_check_limits` reads commands first, then bytes.
    assert!(PATTERNS[13].key.ends_with("sandbox_check_max_commands"));
    assert!(
        PATTERNS[14]
            .key
            .ends_with("sandbox_check_max_command_bytes")
    );
}

fn bounded_command_list(pattern: &Pattern) {
    const LIMITS: (u64, u64) = (32, 4096);
    let long = "x".repeat(4096);
    for good in [
        json!([]),
        json!(["cargo check", "pg_isready"]),
        json!([long]),
    ] {
        assert!(validate_value(pattern, &good, LIMITS), "{good}");
    }
    let many = Value::Array(vec![json!("true"); 33]);
    let too_long = json!(["x".repeat(4097)]);
    for bad in [
        Value::Null,
        json!("cargo check"),
        json!([""]),
        json!(["  "]),
        json!([1]),
        json!(["a\0b"]),
        too_long.clone(),
        many.clone(),
    ] {
        assert!(!validate_value(pattern, &bad, LIMITS));
    }
    // Each limit is its own Setting, and 0 switches it off.
    assert!(validate_value(pattern, &many, (0, 4096)));
    assert!(!validate_value(pattern, &many, (32, 0)));
    assert!(validate_value(pattern, &too_long, (32, 0)));
    assert!(validate_value(pattern, &too_long, (1, 4097)));
    assert!(!validate_value(pattern, &json!([""]), (0, 0)));
}

fn run_shared_playbook(facts: &[(Uuid, Value)]) {
    use aq_playbooks_compiler::draft;
    use aq_playbooks_model::Schema;
    use std::collections::BTreeMap;
    let mut record = crate::builtin::delivery(false);
    record.commands = ["work.read".into(), "capture".into()].into();
    let mut catalog = crate::request::pinned_catalog(&record).unwrap();
    // This offline host isolates the project-facts portion of work.read.
    let read = catalog.commands.get_mut("work.read").unwrap();
    read.outcomes.insert(
        "observed".into(),
        Schema::object(BTreeMap::from([(
            "project_facts".into(),
            aq_playbook_host::project_facts::schema(),
        )])),
    );
    let mut capture = read.clone();
    capture.name = "capture".into();
    capture.public_result_fields.clear();
    capture.input = Schema::object(BTreeMap::from([(
        "checks".into(),
        aq_playbook_host::project_facts::required_checks_schema(),
    )]));
    capture.outcomes = BTreeMap::from([("captured".into(), Schema::Null)]);
    catalog.commands.insert("capture".into(), capture);
    let mut playbook: Value = serde_json::from_str(include_str!(
        "../../../aq-server/tests/it_playbook/fixtures/delivery_reads_the_task.draft.json"
    ))
    .unwrap();
    playbook["steps"]["read"]["edges"]["observed"] = json!("capture");
    playbook["steps"].as_object_mut().unwrap().remove("hold");
    playbook["steps"]["capture"] = json!({"op": {"kind": "invoke", "command": "capture", "bind": "captured", "retry": null,
        "input": {"op": "object", "fields": {"checks": {"op": "ref", "root": "facts_of", "path": ["project_facts", "required_checks"]}}}},
        "edges": {"captured": "delivered"}, "on_error": "failed"});
    let workspace = draft::Workspace {
        markdown: "Read project facts and capture this project's required checks.".into(),
        record: crate::request::engine_record(&record, "settings-1"),
        catalog: crate::request::catalog_for(&record, &catalog).unwrap(),
        facts: BTreeMap::new(),
        draft: playbook,
    };
    let artifact = draft::seal(&workspace).unwrap_or_else(|faults| panic!("{faults:?}"));
    for (project, project_facts) in facts {
        let case = serde_json::from_value(json!({"name": format!("project-{project}"), "situation": "A result uses its own project's checks",
            "start": {"kind":"event", "event":"aq.work.result_ready", "payload": {"task_id":"task-1", "project_id":project, "attempt_id":"attempt-1", "result_id":"result-1", "version":1}},
            "returns": {"work.read":[{"outcome":"observed", "output":{"project_facts":project_facts}}], "capture":[{"outcome":"captured", "output":null}]},
            "expect":{"outcome":"delivered", "calls":[{"command":"work.read", "input":{"subject":{"id":"task-1","revision":1}}}, {"command":"capture", "input":{"checks":project_facts["required_checks"]}}]}})).unwrap();
        let report = aq_playbooks_simulation::cases::run_case(&artifact, &case).unwrap();
        assert!(report.passed, "{report:?}");
    }
}

#[test]
fn one_playbook_reads_two_projects_check_names() {
    run_shared_playbook(&[
        (
            Uuid::from_u128(1),
            json!({"project_id":Uuid::from_u128(1),"required_checks":["correctness"],"renumber_migrations":false,"repository":"org/repo-a","max_returns":3,"max_check_runs":5,"longest_check_wait_ms":3_600_000}),
        ),
        (
            Uuid::from_u128(2),
            json!({"project_id":Uuid::from_u128(2),"required_checks":["check","deployment"],"renumber_migrations":true,"repository":"org/repo-b","max_returns":0,"max_check_runs":1,"longest_check_wait_ms":1000}),
        ),
    ]);
}

#[test]
fn assignment_scope_refuses_missing_and_foreign_playbooks() {
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    assert!(assignment_allowed(Some(None), Some(a)));
    assert!(assignment_allowed(Some(Some(a)), Some(a)));
    assert!(!assignment_allowed(Some(Some(b)), Some(a)));
    assert!(!assignment_allowed(None, Some(a)));
    assert!(assignment_allowed(Some(None), None));
    assert!(!assignment_allowed(Some(Some(a)), None));
    assert!(!assignment_allowed(None, None));
}

#[test]
fn migration_seeds_seven_projects_and_only_server_renumbers() {
    let sql = include_str!("../../../aq-server/migrations/0277_scoped_playbook_settings.sql");
    let mut checks = BTreeMap::new();
    let mut renumber = BTreeMap::new();
    for line in sql
        .lines()
        .filter(|line| line.trim_start().starts_with("('project."))
    {
        let (key, rest) = line
            .trim()
            .trim_start_matches("('")
            .split_once("', '")
            .unwrap();
        let value: Value = serde_json::from_str(rest.split_once("'::jsonb").unwrap().0).unwrap();
        let id = key.split('.').nth(1).unwrap();
        if key.ends_with("required_checks") {
            checks.insert(id, value);
        } else {
            renumber.insert(id, value);
        }
    }
    assert_eq!(checks.len(), 7);
    assert_eq!(renumber.len(), 7);
    assert_eq!(
        checks["c8fb7af5-c55b-51cb-8d44-fe9978c204f2"],
        json!([
            "Browser checks (Playwright + axe)",
            "Typecheck, unit tests and build"
        ])
    );
    assert_eq!(
        checks["f3a48e57-8d6c-589f-a9fc-bd49f1bd6ff0"],
        json!(["correctness"])
    );
    assert_eq!(
        checks["821397dc-1193-5c47-9877-796bd9d3d529"],
        json!(["check", "deployment"])
    );
    assert_eq!(
        checks["86fab20a-e2af-50e7-a17e-79e5128422fd"],
        json!(["Playbook tests"])
    );
    assert_eq!(
        checks["247ad3c0-d889-5a0c-9f00-7c5e72b157af"],
        json!(["fmt, clippy and contracts", "tests", "worker installer"])
    );
    assert_eq!(
        checks["5087ad45-43af-43fb-b390-0a3f408dac3b"],
        json!(["build and test", "browser-smoke"])
    );
    let server = "a22afccc-d61a-5f77-aef8-9fd73311c68a";
    let names = checks[server].as_array().unwrap();
    assert_eq!(names.len(), 18);
    for shard in 1..=6 {
        assert!(names.contains(&json!(format!("tests (shard {shard}/6)"))));
    }
    for (project, on) in renumber {
        assert_eq!(on, json!(project == server));
    }
}
