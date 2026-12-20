//! Settings values use the same revision fence, idempotency and validation as HTTP.
use super::*;

const SET: &str = r#"{"type":"object","additionalProperties":false,"required":["key","value","expected_revision","operation_id"],"properties":{"key":{"type":"string","minLength":1},"value":{},"expected_revision":{"type":"string","pattern":"^(0|[1-9][0-9]{0,18})$","description":"Revision returned by settings.get, or 0 to create a collection member"},"operation_id":{"type":"string","format":"uuid"},"reason":{"type":"string","minLength":1,"maxLength":1024}}}"#;

fn scoped(command: CommandSpec, path: &'static str) -> CommandSpec {
    CommandSpec {
        supervisor: command.owner.map(|route| Route { path, ..route }),
        ..command
    }
}

pub(super) fn commands() -> Vec<CommandSpec> {
    vec![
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
    ]
}
