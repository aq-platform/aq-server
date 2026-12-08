//! Settings values use the same revision fence, idempotency and validation as HTTP.
use super::*;

macro_rules! group {
    ($name:literal, $path:literal, $field:literal, $type:literal) => {
        [
            owner(
                concat!("settings.", $name, ".show"),
                "dashboard.read",
                concat!("Read Settings ", $path, " and its revision (owner or global supervisor)"),
                concat!("/api/settings/", $path),
            ),
            with_method(
                owner_write(
                    concat!("settings.", $name, ".set"),
                    "intelligence.admin",
                    concat!("Set Settings ", $path, " at expected_revision; retry with the same operation_id (owner or global supervisor)"),
                    post_route(
                        concat!("/api/settings/", $path),
                        &[],
                        concat!(
                            r#"{"type":"object","additionalProperties":false,"required":[""#,
                            $field,
                            r#"","expected_revision","operation_id"],"properties":{""#,
                            $field,
                            r#"":{"type":""#,
                            $type,
                            r#""},"expected_revision":{"type":"string","pattern":"^[0-9]+$","description":"Revision returned by show"},"operation_id":{"type":"string","format":"uuid"}}}"#,
                        ),
                    ),
                ),
                "PUT",
            ),
        ]
    };
}

const SET: &str = r#"{"type":"object","additionalProperties":false,"required":["key","value","expected_revision","operation_id"],"properties":{"key":{"type":"string","minLength":1},"value":{},"expected_revision":{"type":"string","pattern":"^(0|[1-9][0-9]{0,18})$","description":"Revision returned by settings.get, or 0 to create a collection member"},"operation_id":{"type":"string","format":"uuid"},"reason":{"type":"string","minLength":1,"maxLength":1024}}}"#;

fn scoped(command: CommandSpec, path: &'static str) -> CommandSpec {
    CommandSpec {
        supervisor: command.owner.map(|route| Route { path, ..route }),
        ..command
    }
}

pub(super) fn commands() -> Vec<CommandSpec> {
    let mut commands = [
        group!(
            "selection_defaults",
            "selection-defaults",
            "selection_defaults",
            "object"
        ),
        group!("profiles.limits", "profiles/limits", "limits", "object"),
        group!("routing_document", "routing-document", "markdown", "string"),
        group!(
            "observation_limits",
            "observation-limits",
            "limits",
            "object"
        ),
        group!("node_limits", "node-limits", "limits", "object"),
        group!("authoring_limits", "authoring-limits", "limits", "object"),
        group!(
            "source_retention_limits",
            "source-retention-limits",
            "limits",
            "object"
        ),
        group!(
            "supervisor_document",
            "supervisor-document",
            "markdown",
            "string"
        ),
        group!(
            "delivery_document",
            "delivery-document",
            "markdown",
            "string"
        ),
        group!("delivery_limits", "delivery-limits", "limits", "object"),
        group!("supervisor_limits", "supervisor-limits", "limits", "object"),
        group!(
            "global_supervisor_document",
            "global-supervisor-document",
            "markdown",
            "string"
        ),
    ]
    .concat();
    commands.extend([
        scoped(
            owner(
                "settings.list",
                "dashboard.read",
                "List readable settings keys and their revisions",
                "/api/v1/settings/list",
            ),
            "/v1/supervisor/settings/list",
        ),
        scoped(
            owner(
                "settings.get",
                "dashboard.read",
                "Read the value and revision of one settings key",
                "/api/v1/settings/value",
            ),
            "/v1/supervisor/settings/value",
        ),
        scoped(
            with_method(
                owner_write(
                    "settings.set",
                    "settings.admin",
                    "Set a key at its expected revision and retain an idempotent receipt",
                    post_route("/api/v1/settings/value", &[], SET),
                ),
                "PUT",
            ),
            "/v1/supervisor/settings/value",
        ),
    ]);
    commands
}
