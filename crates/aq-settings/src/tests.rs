use super::*;
use serde_json::{Value, json};
use uuid::Uuid;

#[test]
fn key_grammar_and_segment_prefixes() {
    let project = Uuid::new_v4();
    let path = format!("project.{project}.binding.default_role");
    assert_eq!(Key::parse(&path).unwrap().project(), Some(project));
    for key in [
        "global",
        "global.intelligence.profiles.standard-high",
        "global.swarm.limits.open%2Eai",
        "global.items.%C3%A9",
        &format!("global.{}", "a".repeat(128)),
    ] {
        assert!(Key::parse(key).is_some(), "{key}");
    }
    for key in [
        "",
        "globals",
        "project",
        "project.invalid",
        "global.",
        "global..roles",
        "global._name",
        "global.Name",
        "global.bad%",
        "global.bad%FF",
        "global.bad%00",
        &format!("global.{}", "a".repeat(129)),
    ] {
        assert!(Key::parse(key).is_none(), "{key}");
    }
    assert!(key::under("global.roles.developer", "global.roles"));
    assert!(!key::under("global.roles.developer", "global.role"));
}

#[test]
fn scope_matrix_checks_every_class_and_project_identity() {
    let own = Uuid::new_v4();
    let other = Uuid::new_v4();
    let callers = [
        Caller::Owner,
        Caller::GlobalSupervisor,
        Caller::ProjectSupervisor(own),
        Caller::ProjectSupervisor(other),
    ];
    let own_key = format!("project.{own}.binding");
    let project = Key::parse(&own_key).unwrap();
    let global = Key::parse("global.setting").unwrap();
    let rw = (true, true);
    let read = (true, false);
    let denied = (false, false);
    for (class, key, expected) in [
        (Class::Delegable, &project, [rw, rw, rw, denied]),
        (Class::Project, &project, [rw, rw, read, denied]),
        (Class::Global, &global, [rw, rw, denied, denied]),
        (Class::OwnerWrite, &global, [rw, read, denied, denied]),
        (Class::Secret, &global, [read, read, denied, denied]),
        (Class::ReadOnly, &project, [read, read, read, denied]),
        (Class::ReadOnly, &global, [read, read, denied, denied]),
    ] {
        for (caller, expected) in callers.into_iter().zip(expected) {
            let access = class.access(key, caller);
            assert_eq!(
                (access.read, access.write),
                expected,
                "{class:?}, {caller:?}"
            );
        }
    }
}

#[test]
fn a_field_merge_preserves_other_values_and_checks_every_changed_field() {
    let before = json!({
        "digest_interval_ms": 30000, "server_restart_enabled": false,
        "nested": {"first": 1, "second": "keep"},
    });
    let mut after = before.clone();
    assert!(merge_field(&mut after, &["nested", "first"], json!(2)));
    assert!(!merge_field(&mut after, &["missing", "field"], json!(3)));
    assert_eq!(after["nested"], json!({"first":2,"second":"keep"}));
    let unit = "global.supervisor_limits";
    let changed = changed_fields(unit, &before, &after);
    assert_eq!(changed, ["global.supervisor_limits.nested.first"]);
    authorize_changes(Caller::GlobalSupervisor, Class::Global, None, &changed).unwrap();
    let mut optional = after.clone();
    assert!(merge_field(
        &mut optional,
        &["nested", "optional"],
        Value::Null
    ));
    assert_eq!(
        changed_fields(unit, &after, &optional),
        ["global.supervisor_limits.nested.optional"]
    );

    after["server_restart_enabled"] = json!(true);
    let changed = changed_fields(unit, &before, &after);
    assert!(matches!(
        authorize_changes(Caller::GlobalSupervisor, Class::Global, None, &changed),
        Err(Error::Forbidden { key, class: Class::OwnerWrite, needs: "owner" })
            if key == "global.supervisor_limits.server_restart_enabled"
    ));
    authorize_changes(Caller::Owner, Class::Global, None, &changed).unwrap();
    let changed = changed_fields(unit, &before, &json!({}));
    assert!(authorize_changes(Caller::GlobalSupervisor, Class::Global, None, &changed).is_err());
    assert_eq!(
        field_class(
            &format!("global.supervisors.{own}", own = Uuid::nil()),
            Class::Global,
            Some(Uuid::nil())
        ),
        Class::OwnerWrite
    );
}

#[test]
fn keys_resolve_to_their_unit_and_field() {
    const PATTERNS: &[Pattern] = &[
        Pattern {
            key: "global.roles",
            shape: Shape::Collection,
            fields: false,
            class: Class::Global,
            value_type: "markdown_document",
            summary: "",
            grammar: "",
            replaces: None,
        },
        Pattern {
            key: "global.supervisor_limits",
            shape: Shape::Unit,
            fields: true,
            class: Class::Global,
            value_type: "object",
            summary: "",
            grammar: "",
            replaces: None,
        },
    ];
    let role = resolve(PATTERNS, "global.roles.developer").unwrap();
    assert_eq!(
        (role.key, role.id, role.field),
        ("global.roles.developer", "developer", None)
    );
    for key in [
        "global.roles",
        "global.roles.developer.field",
        "global.supervisor_limits_other",
        "global.supervisor",
    ] {
        assert!(resolve(PATTERNS, key).is_none(), "{key}");
    }
    let unit = resolve(PATTERNS, "global.supervisor_limits").unwrap();
    assert_eq!((unit.key, unit.field), ("global.supervisor_limits", None));
    let field = resolve(PATTERNS, "global.supervisor_limits.nested.first").unwrap();
    assert_eq!(
        (field.key, field.field),
        ("global.supervisor_limits", Some("nested.first"))
    );
    let value = json!({"nested": {"first": 1}, "flag": null});
    assert_eq!(field_value(&value, "nested.first"), Some(&json!(1)));
    assert_eq!(field_value(&value, "flag"), Some(&Value::Null));
    assert_eq!(field_value(&value, "nested.missing"), None);
    let mut fields = Vec::new();
    collect_fields("global.supervisor_limits", &value, &mut fields);
    assert_eq!(
        fields,
        [
            ("global.supervisor_limits.flag".to_owned(), "nullable"),
            ("global.supervisor_limits.nested".to_owned(), "object"),
            (
                "global.supervisor_limits.nested.first".to_owned(),
                "integer"
            ),
        ]
    );
}
