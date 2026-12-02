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

pub(super) fn commands() -> Vec<CommandSpec> {
    [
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
    .concat()
}
