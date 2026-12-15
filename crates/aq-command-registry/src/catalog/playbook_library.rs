//! Scoped library commands for authenticated owners and supervisors.
//! The library enforces the stored scope and revision on the same HTTP
//! handlers as the dashboard. There is no task-agent authoring route.
use super::*;

pub(super) const COMMANDS: &[CommandSpec] = &[
    owner(
        "playbook.library.list",
        "dashboard.read",
        "List visible playbooks. Optionally filter by project_id",
        "/api/playbooks/library",
    ),
    owner(
        "playbook.library.show",
        "dashboard.read",
        "Inspect a playbook, its revision and compile status",
        "/api/playbooks/library/{id}",
    ),
    owner(
        "playbook.library.description",
        "dashboard.read",
        "Read the current playbook description",
        "/api/playbooks/library/{id}/description",
    ),
    owner(
        "playbook.library.compiles",
        "dashboard.read",
        "List compile history including compile IDs, differences and outstanding questions",
        "/api/playbooks/library/{id}/compiles",
    ),
    owner(
        "playbook.library.compile_description",
        "dashboard.read",
        "Read the saved description for compile cid",
        "/api/playbooks/library/{id}/compiles/{cid}/description",
    ),
    owner(
        "playbook.library.graph",
        "dashboard.read",
        "Inspect the playbook graph, optionally at a specific compile ID",
        "/api/playbooks/library/{id}/graph",
    ),
    owner_write(
        "playbook.library.create",
        "playbook.author",
        "Create a named playbook in the server or project scope. The name must be unique in that scope",
        post_route(
            "/api/playbooks/library",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["name","scope","purpose"],"properties":{"name":{"type":"string","minLength":1,"maxLength":128},"scope":{"oneOf":[{"type":"object","additionalProperties":false,"required":["kind"],"properties":{"kind":{"const":"server"}}},{"type":"object","additionalProperties":false,"required":["kind","project_id"],"properties":{"kind":{"const":"project"},"project_id":{"type":"string","format":"uuid"}}}]},"purpose":{"type":"string","minLength":1,"maxLength":1024}}}"#,
        ),
    ),
    with_method(
        owner_write(
            "playbook.library.edit",
            "playbook.author",
            "Save the description at the expected revision. Use playbook.library.compile separately",
            post_route(
                "/api/playbooks/library/{id}/description",
                &[],
                r#"{"type":"object","additionalProperties":false,"required":["id","markdown","expected_revision"],"properties":{"id":{"type":"string","minLength":1},"markdown":{"type":"string"},"expected_revision":{"type":"integer","minimum":0}}}"#,
            ),
        ),
        "PUT",
    ),
    owner_write(
        "playbook.library.compile",
        "playbook.author",
        "Compile the saved description at the expected revision. Check compile history before retrying",
        post_route(
            "/api/playbooks/library/{id}/compiles",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["id","expected_revision"],"properties":{"id":{"type":"string","minLength":1},"expected_revision":{"type":"integer","minimum":0}}}"#,
        ),
    ),
    owner_write(
        "playbook.library.answer",
        "playbook.author",
        "Answer the outstanding question for compile cid",
        post_route(
            "/api/playbooks/library/{id}/compiles/{cid}/answer",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["id","cid","answer"],"properties":{"id":{"type":"string","minLength":1},"cid":{"type":"string","pattern":"^[1-9][0-9]{0,18}$"},"answer":{"enum":["keep","intended"]}}}"#,
        ),
    ),
    owner_write(
        "playbook.library.restore",
        "playbook.author",
        "Restore the playbook from compile cid. Inspect its description and graph before restoring",
        post_route(
            "/api/playbooks/library/{id}/compiles/{cid}/restore",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["id","cid"],"properties":{"id":{"type":"string","minLength":1},"cid":{"type":"string","pattern":"^[1-9][0-9]{0,18}$"}}}"#,
        ),
    ),
    with_method(
        owner_write(
            "playbook.library.delete",
            "playbook.author",
            "Delete an unassigned playbook at the expected revision",
            Route::get("/api/playbooks/library/{id}", &[]),
        ),
        "DELETE",
    ),
];
