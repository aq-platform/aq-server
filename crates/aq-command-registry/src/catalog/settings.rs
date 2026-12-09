//! Settings values use the same revision fence, idempotency and validation as HTTP.
use super::*;

/// A legacy `settings.<group>.show/set` pair. Each names its replacement key.
macro_rules! group {
    ($name:literal, $path:literal, $field:literal, $type:literal, $key:literal) => {
        [
            replaced(owner(
                concat!("settings.", $name, ".show"),
                "dashboard.read",
                concat!("Read Settings ", $path, " and its revision (owner or global supervisor)"),
                concat!("/api/settings/", $path),
            ), "settings.get", $key),
            replaced(with_method(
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
            ), "settings.set", $key),
        ]
    };
}

const fn replaced(mut command: CommandSpec, by: &'static str, key: &'static str) -> CommandSpec {
    command.replaced_by = Some(ReplacedBy { command: by, key });
    command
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
            "object",
            "global.selection_defaults"
        ),
        group!(
            "profiles.limits",
            "profiles/limits",
            "limits",
            "object",
            "global.store_limits"
        ),
        group!(
            "routing_document",
            "routing-document",
            "markdown",
            "string",
            "global.documents.routing"
        ),
        group!(
            "observation_limits",
            "observation-limits",
            "limits",
            "object",
            "global.observation_limits"
        ),
        group!(
            "node_limits",
            "node-limits",
            "limits",
            "object",
            "global.node_limits"
        ),
        group!(
            "authoring_limits",
            "authoring-limits",
            "limits",
            "object",
            "global.authoring_limits"
        ),
        group!(
            "source_retention_limits",
            "source-retention-limits",
            "limits",
            "object",
            "global.source_retention_limits"
        ),
        group!(
            "supervisor_document",
            "supervisor-document",
            "markdown",
            "string",
            "global.documents.project_supervisor"
        ),
        group!(
            "delivery_document",
            "delivery-document",
            "markdown",
            "string",
            "global.documents.delivery"
        ),
        group!(
            "delivery_limits",
            "delivery-limits",
            "limits",
            "object",
            "global.delivery_limits"
        ),
        group!(
            "supervisor_limits",
            "supervisor-limits",
            "limits",
            "object",
            "global.supervisor_limits"
        ),
        group!(
            "global_supervisor_document",
            "global-supervisor-document",
            "markdown",
            "string",
            "global.documents.global_supervisor"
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
