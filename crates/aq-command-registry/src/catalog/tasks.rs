//! Tasks, their comment threads and graph queries.
use super::*;

const AGENT_TASK: &str = r#"{"type":"object","additionalProperties":false,"required":["operation_id","title"],"properties":{"operation_id":{"type":"string","format":"uuid"},"title":{"type":"string","minLength":1,"maxLength":512},"body":{"type":"string","maxLength":32768},"acceptance_criteria":{"type":"string","maxLength":8192},"labels":{"type":"array","maxItems":16,"items":{"type":"string","minLength":1,"maxLength":128}},"parent_id":{"anyOf":[{"type":"string","format":"uuid"},{"const":"self"},{"type":"null"}]},"priority":{"type":"integer","minimum":1,"maximum":300},"task_type":{"type":"string","minLength":1,"maxLength":128},"task_state":{"enum":["active","draft"]},"expected_project_revision":{"type":"string","pattern":"^[1-9][0-9]{0,18}$"},"role":{"type":"string","minLength":1,"maxLength":128,"description":"The role the task expects; it must exist. Absent: the project's default role"},"intelligence_hint":{"type":"null","description":"An agent cannot choose the intelligence of a task it creates"}}}"#;
/// The agent's scoped graph read of the task named by `task_id`.
const fn graph_task(kind: &'static str, defaults: &'static str, params: &'static str) -> Route {
    Route {
        method: "POST",
        path: "/v1/agent/graph/read",
        body: Body::GraphRead(Some(kind), defaults),
        params: Params::Inline(params),
        rename: &[("node_id", "task_id")],
    }
}
/// The agent's revisioned comment edit or delete: the comment and the
/// revision it expects (the route takes them from `params`, not a subject).
const COMMENT_EDIT: &str = r#"{"type":"object","additionalProperties":false,"required":["operation_id","comment_id","expected_revision","body"],"properties":{"operation_id":{"type":"string","format":"uuid"},"comment_id":{"type":"string","format":"uuid"},"expected_revision":{"type":"string","pattern":"^[1-9][0-9]{0,18}$"},"body":{"type":"string","minLength":1,"maxLength":16384}}}"#;
const COMMENT_DELETE: &str = r#"{"type":"object","additionalProperties":false,"required":["operation_id","comment_id","expected_revision"],"properties":{"operation_id":{"type":"string","format":"uuid"},"comment_id":{"type":"string","format":"uuid"},"expected_revision":{"type":"string","pattern":"^[1-9][0-9]{0,18}$"}}}"#;

const fn task(name: &'static str, path: &'static str, summary: &'static str) -> CommandSpec {
    read(name, op::TASK_READ, T, summary).with_owner(Some(Route::get(path, TASK)))
}

const fn task_create() -> CommandSpec {
    let mut task_create = mutation(
        "task.create",
        op::TASK_CREATE_SUBTASK,
        TargetRule::ParentTask {
            field: "parent_id",
            unparented: op::TASK_CREATE_PROJECT,
        },
        "Create a task (a subtask when parent_id is given)",
    );
    task_create.supervisor = Some(Route::action());
    // An agent's subtask: parent_id "self" or omitted is its own task; the
    // project revision is the current one unless given.
    task_create.agent = Some(Route::post(
        "/v1/agent/tasks",
        Body::Versioned,
        Params::Inline(AGENT_TASK),
    ));
    task_create
}

const fn graph_create() -> CommandSpec {
    let mut graph_create = mutation(
        "task.graph.create",
        op::TASK_CREATE_SUBTASK,
        TargetRule::ParentTask {
            field: "parent_id",
            unparented: op::TASK_CREATE_PROJECT,
        },
        "Create several related tasks and their edges in one operation",
    );
    graph_create.supervisor = Some(Route::action());
    graph_create
}

const HOME_TASK: &[(&str, &str)] = &[("home", "home_project_id"), ("task", "task_id")];
const WORKSPACE_DELIVERY_PATH: &str =
    "/api/projects/{project}/tasks/{task}/results/{report}/workspace-delivery";
const WORKSPACE_DELIVERY: &[(&str, &str)] = &[
    ("project", "home_project_id"),
    ("task", "task_id"),
    ("report", "result_id"),
];
const WORKSPACE_DELIVERY_ATTEST: &str = r#"{"type":"object","additionalProperties":false,"required":["home_project_id","task_id","result_id","operation_id","action"],"properties":{"home_project_id":{"type":"string","format":"uuid"},"task_id":{"type":"string","format":"uuid"},"result_id":{"type":"string","format":"uuid","description":"The task's current retained result"},"operation_id":{"type":"string","format":"uuid","description":"Your ID for this record; repeat it to retry safely"},"action":{"oneOf":[{"type":"object","additionalProperties":false,"required":["kind","heads","verdict","evidence"],"properties":{"kind":{"const":"integrated_checks"},"heads":{"type":"object","description":"Every project of the plan mapped to its exact head, as task.workspace.delivery.show lists them","additionalProperties":{"type":"string","pattern":"^[0-9a-f]{40}([0-9a-f]{24})?$"}},"verdict":{"enum":["passed","failed"]},"evidence":{"type":"string","minLength":1,"maxLength":2048,"description":"Where the run of each head can be read, for example the check run URLs"}}},{"type":"object","additionalProperties":false,"required":["kind","target_project_id","head","evidence"],"properties":{"kind":{"const":"external_delivery"},"target_project_id":{"type":"string","format":"uuid"},"head":{"type":"string","pattern":"^[0-9a-f]{40}([0-9a-f]{24})?$"},"evidence":{"type":"string","minLength":1,"maxLength":2048,"description":"The merged pull request that delivered this head"}}},{"type":"object","additionalProperties":false,"required":["kind","target_project_id","head","pull_request"],"properties":{"kind":{"const":"verify_merge"},"target_project_id":{"type":"string","format":"uuid"},"head":{"type":"string","pattern":"^[0-9a-f]{40}([0-9a-f]{24})?$"},"pull_request":{"type":"integer","minimum":1,"maximum":1000000000}}}]}}}"#;
const TARGET_REQUEST: &[(&str, &str)] = &[
    ("target", "target_project_id"),
    ("home", "home_project_id"),
    ("task", "task_id"),
];
const OWNER_WORKSPACE_PATH: &str = "/api/projects/{home}/tasks/{task}/workspace";
const OWNER_WORKSPACE_REQUEST: &str = r##"{"type":"object","additionalProperties":false,"properties":{"home_project_id":{"type":"string","format":"uuid"},"task_id":{"type":"string","format":"uuid"},"target_project_id":{"type":"string","format":"uuid"},"access":{"enum":["read","write"]},"service":{"const":"postgres"},"workspace":{"type":"array","minItems":1,"maxItems":17,"uniqueItems":true,"description":"At most 16 distinct target projects and one PostgreSQL request","items":{"$ref":"#/$defs/requirement"}}},"$defs":{"requirement":{"oneOf":[{"type":"object","additionalProperties":false,"properties":{"target_project_id":{"type":"string","format":"uuid"},"access":{"enum":["read","write"]}},"required":["target_project_id","access"]},{"type":"object","additionalProperties":false,"properties":{"service":{"const":"postgres"}},"required":["service"]}]}},"oneOf":[{"required":["target_project_id","access"],"not":{"anyOf":[{"required":["service"]},{"required":["workspace"]}]}},{"required":["service"],"not":{"anyOf":[{"required":["target_project_id"]},{"required":["access"]},{"required":["workspace"]}]}},{"required":["workspace"],"not":{"anyOf":[{"required":["target_project_id"]},{"required":["access"]},{"required":["service"]}]}}],"required":["home_project_id","task_id"]}"##;
const AGENT_WORKSPACE_REQUEST: &str = r##"{"type":"object","additionalProperties":false,"properties":{"operation_id":{"type":"string","format":"uuid"},"target_project_id":{"type":"string","format":"uuid"},"access":{"enum":["read","write"]},"service":{"const":"postgres"},"workspace":{"type":"array","minItems":1,"maxItems":17,"uniqueItems":true,"description":"At most 16 distinct target projects and one PostgreSQL request","items":{"$ref":"#/$defs/requirement"}}},"$defs":{"requirement":{"oneOf":[{"type":"object","additionalProperties":false,"properties":{"target_project_id":{"type":"string","format":"uuid"},"access":{"enum":["read","write"]}},"required":["target_project_id","access"]},{"type":"object","additionalProperties":false,"properties":{"service":{"const":"postgres"}},"required":["service"]}]}},"oneOf":[{"required":["target_project_id","access"],"not":{"anyOf":[{"required":["service"]},{"required":["workspace"]}]}},{"required":["service"],"not":{"anyOf":[{"required":["target_project_id"]},{"required":["access"]},{"required":["workspace"]}]}},{"required":["workspace"],"not":{"anyOf":[{"required":["target_project_id"]},{"required":["access"]},{"required":["service"]}]}}]}"##;
const AGENT_WORKSPACE_WITHDRAW: &str = r#"{"type":"object","additionalProperties":false,"properties":{"target_project_id":{"type":"string","format":"uuid"},"service":{"const":"postgres"}},"oneOf":[{"required":["target_project_id"],"not":{"required":["service"]}},{"required":["service"],"not":{"required":["target_project_id"]}}]}"#;
const OWNER_WORKSPACE_WITHDRAW: &str = r#"{"type":"object","additionalProperties":false,"properties":{"target_project_id":{"type":"string","format":"uuid"},"service":{"const":"postgres"},"home_project_id":{"type":"string","format":"uuid"},"task_id":{"type":"string","format":"uuid"}},"oneOf":[{"required":["target_project_id"],"not":{"required":["service"]}},{"required":["service"],"not":{"required":["target_project_id"]}}],"required":["home_project_id","task_id"]}"#;
const OWNER_WORKSPACE_DECISION: &str = r#"{"type":"object","additionalProperties":false,"required":["target_project_id","home_project_id","task_id","project_revision","commit_oid","access","decision"],"properties":{"target_project_id":{"type":"string","format":"uuid"},"home_project_id":{"type":"string","format":"uuid"},"task_id":{"type":"string","format":"uuid"},"project_revision":{"type":"integer","minimum":1},"commit_oid":{"type":"string","pattern":"^[0-9a-f]{40}$"},"access":{"enum":["read","write"]},"decision":{"enum":["approved","denied"]}}}"#;

pub(super) const COMMANDS: &[CommandSpec] = &[
    agent(
        read(
            "task.workspace.targets",
            op::WORKSPACE_REQUEST,
            TargetRule::AttemptTask,
            "List projects and access modes this task may request with task.workspace.request",
        ),
        Route::post(
            "/v1/agent/workspace/targets",
            Body::Params,
            Params::Inline(r#"{"type":"object","additionalProperties":false,"properties":{}}"#),
        ),
    ),
    agent(
        mutation(
            "task.workspace.request",
            op::WORKSPACE_REQUEST,
            TargetRule::AttemptTask,
            "Request a sibling project checkout or a private PostgreSQL service for this task; AQ retains its edits before relaunch",
        )
        .with_owner(Some(post_route(OWNER_WORKSPACE_PATH, HOME_TASK, OWNER_WORKSPACE_REQUEST))),
        Route::post(
            "/v1/agent/workspace/request",
            Body::Params,
            Params::Inline(AGENT_WORKSPACE_REQUEST),
        ),
    ),
    agent(
        mutation(
            "task.workspace.withdraw",
            op::WORKSPACE_REQUEST,
            TargetRule::AttemptTask,
            "Remove a service or source request from this task's workspace",
        ).with_owner(Some(post_route(
            "/api/projects/{home}/tasks/{task}/workspace/withdraw", HOME_TASK, OWNER_WORKSPACE_WITHDRAW,
        ))),
        Route::post("/v1/agent/workspace/withdraw", Body::Params, Params::Inline(AGENT_WORKSPACE_WITHDRAW)),
    ),
    read("task.workspace.show", "project.admin", T, "Show a task's requested sources and services")
        .with_owner(Some(Route::get(OWNER_WORKSPACE_PATH, HOME_TASK))),
    read(
        "task.workspace.delivery.show",
        "project.admin",
        TargetRule::Own,
        "Read the delivery evidence of a result whose task used sibling workspaces: each checkout's exact head, missing inputs, target acceptance and whether integrated checks are satisfied (global supervisor and owner)",
    )
    .with_owner(Some(Route::get(WORKSPACE_DELIVERY_PATH, WORKSPACE_DELIVERY))),
    owner_write(
        "task.workspace.delivery.attest",
        "project.admin",
        "Record delivery evidence for a result whose task changed a sibling workspace (global supervisor and owner). integrated_checks: you ran, or read, the required checks of every repository at exactly the heads you name; name every head of the plan, and the record is void once any head changes. external_delivery: a sibling's change was merged outside AQ; give the merged pull request. verify_merge: AQ reads the forge and records the merged pull request at the exact head",
        post_route(WORKSPACE_DELIVERY_PATH, WORKSPACE_DELIVERY, WORKSPACE_DELIVERY_ATTEST),
    ),
    read(
        "project.workspace.requests",
        "project.admin",
        TargetRule::Project("target_project_id"),
        "List pending and denied workspace source requests for a target project",
    )
    .with_owner(Some(Route::get(
        "/api/projects/{target}/workspace-requests",
        &[("target", "target_project_id")],
    ))),
    owner_write(
        "project.workspace.decide",
        "project.admin",
        "Approve or deny a source request at its reviewed project revision, commit and access",
        post_route(
            "/api/projects/{target}/workspace-requests/{home}/{task}/decision",
            TARGET_REQUEST,
            OWNER_WORKSPACE_DECISION,
        ),
    ),
    owner_write(
        "workspace.binding.reapprove",
        "project.admin",
        "Refresh an approved read share to the target's current revision and configured head (re-pins and retains the new commit; repository, generation and access never change), or approve the exact pending source request it names, using an answered owner decision; use an owner-selected question.ask workspace_approval choice at its answered revision, or answer JSON naming action workspace.binding.reapprove and the exact home_project_id, task_id, workspace_id, target_project_id and access. With Setting global.supervisor_limits.read_grants_enabled, leave out decision_id and decision_revision to grant read access yourself, without asking the owner",
        post_route(
            "/api/workspace-bindings/reapprove",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["home_project_id","task_id","workspace_id","target_project_id","access"],"properties":{"decision_id":{"type":"string","format":"uuid"},"decision_revision":{"type":"integer","minimum":1},"home_project_id":{"type":"string","format":"uuid"},"task_id":{"type":"string","format":"uuid"},"workspace_id":{"type":"string","format":"uuid"},"target_project_id":{"type":"string","format":"uuid"},"access":{"enum":["read","write"]}}}"#,
        ),
    ),
    task_create(),
    graph_create(),
    read("task.list", op::TASK_READ, P, "Tasks in a project").with_owner(Some(Route::get(
        "/api/human/projects/{project}/tasks",
        PROJ,
    ))),
    agent(
        task(
            "task.show",
            "/api/human/projects/{project}/tasks/{node}",
            "One task",
        ),
        graph_task("get", "{}", task_params!("")),
    ),
    CommandSpec {
        agent: Some(graph_task(
            "relationships",
            r#"{"direction":"outgoing","edge_types":["parent-child"],"limit":64,"cursor":null}"#,
            task_params!(r#","limit":{"type":"integer","minimum":1,"maximum":64}"#),
        )),
        ..read(
            "task.children",
            op::TASK_READ,
            T,
            "A task's direct subtasks (its outgoing parent-child edges)",
        )
    },
    task(
        "task.graph.show",
        "/api/human/projects/{project}/tasks/{node}/graph",
        "A task's dependency graph",
    ),
    agent(
        task(
            "task.history",
            "/api/human/projects/{project}/tasks/{node}/history",
            "A task's history",
        ),
        graph_task(
            "history",
            r#"{"limit":20,"cursor":null}"#,
            task_params!(
                r#","limit":{"type":"integer","minimum":1,"maximum":64},"cursor":{"anyOf":[{"type":"string","minLength":1,"maxLength":2048},{"type":"null"}]}"#
            ),
        ),
    ),
    task(
        "task.summary",
        "/api/human/projects/{project}/tasks/{node}/summary",
        "A task's work summary",
    ),
    task(
        "task.work",
        "/api/human/projects/{project}/tasks/{node}/work",
        "A task's attempts and work; execution.worker_build captures the node's registered worker_version and worker_commit when offered (null for older attempts); see HumanWorkerBuild in protocol/human-graph/v1/schema.json",
    ),
    task(
        "task.admission.inspect",
        "/api/human/projects/{project}/tasks/{node}/admission",
        "Inspect one task's worker admission and exclusion evidence",
    ),
    read(
        "task.overview",
        op::TASK_READ,
        TargetRule::Own,
        "Tasks across projects",
    )
    .with_owner(get("/api/human/overview/tasks")),
    owner(
        "task.label_progress",
        "dashboard.read",
        "Task counts, story points, percent complete and documents by label across your projects",
        "/api/human/work/label-progress",
    ),
    owner(
        "task.label_durations",
        "dashboard.read",
        "Completed-task durations and remaining story points of one label in one project",
        "/api/human/work/label-durations",
    ),
    read(
        "task.project_durations",
        "dashboard.read",
        P,
        "Completed-task durations and remaining story points across one project",
    )
    .with_owner(get("/api/human/work/project-durations")),
    agent(
        read(
            "comment.list",
            op::COMMENT_READ,
            T,
            "A task's comment thread, newest first",
        )
        .with_owner(Some(Route::get(
            "/api/human/projects/{project}/tasks/{node}/comments",
            TASK,
        ))),
        Route::post(
            "/v1/agent/comments/list",
            Body::Versioned,
            Params::Inline(task_params!(
                r#","cursor":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100}"#
            )),
        ),
    ),
    agent(
        mutation(
            "task.comment.add",
            op::COMMENT_WRITE,
            TargetRule::OwnTask,
            "Comment on a task (an agent comments on its own task); `input` marks something its next attempt can act on",
        ),
        Route::post(
            "/v1/agent/comments",
            Body::Versioned,
            Params::Inline(
                r#"{"type":"object","additionalProperties":false,"required":["operation_id","body"],"properties":{"operation_id":{"type":"string","format":"uuid"},"body":{"type":"string","minLength":1,"maxLength":16384}}}"#,
            ),
        ),
    ),
    agent(
        mutation(
            "task.comment.edit",
            op::COMMENT_WRITE,
            TargetRule::Comment("comment_id"),
            "Edit a comment at its current revision (an agent edits only its own)",
        ),
        Route::post(
            "/v1/agent/comments/edit",
            Body::Versioned,
            Params::Inline(COMMENT_EDIT),
        ),
    ),
    agent(
        mutation(
            "task.comment.delete",
            op::COMMENT_WRITE,
            TargetRule::Comment("comment_id"),
            "Delete a comment at its current revision (an agent deletes only its own)",
        ),
        Route::post(
            "/v1/agent/comments/delete",
            Body::Versioned,
            Params::Inline(COMMENT_DELETE),
        ),
    ),
    read(
        "knowledge.list",
        op::KNOWLEDGE_READ,
        P,
        "Knowledge records in a project",
    )
    .with_owner(Some(Route::get(
        "/api/human/projects/{project}/knowledge",
        PROJ,
    ))),
    agent(
        read(
            "knowledge.show",
            op::KNOWLEDGE_READ,
            P,
            "One knowledge record",
        )
        .with_owner(Some(Route::get(
            "/api/human/projects/{project}/knowledge/{node}",
            KNOW,
        ))),
        Route::post(
            "/v1/agent/graph/read",
            Body::GraphRead(Some("get"), "{}"),
            Params::Inline(
                r#"{"type":"object","additionalProperties":false,"required":["node_id"],"properties":{"node_id":{"type":"string","format":"uuid"}}}"#,
            ),
        ),
    ),
    agent(
        read(
            "knowledge.search",
            op::KNOWLEDGE_READ,
            P,
            "Search tasks and knowledge",
        )
        .with_owner(get("/api/v1/search")),
        Route::post(
            "/v1/agent/graph/read",
            Body::GraphRead(
                Some("search"),
                r#"{"kind_filter":null,"limit":20,"cursor":null}"#,
            ),
            Params::Inline(
                r#"{"type":"object","additionalProperties":false,"required":["text"],"properties":{"text":{"type":"string","minLength":1,"maxLength":1024},"kind_filter":{"anyOf":[{"enum":["task","knowledge"]},{"type":"null"}]},"limit":{"type":"integer","minimum":1,"maximum":64},"cursor":{"anyOf":[{"type":"string"},{"type":"null"}]}}}"#,
            ),
        ),
    ),
    CommandSpec {
        agent: Some(Route::post(
            "/v1/agent/graph/read",
            Body::GraphRead(None, "{}"),
            Params::Inline(
                r#"{"type":"object","additionalProperties":false,"required":["query"],"properties":{"query":{"$ref":"protocol/agent-access/v1/schema.json#/$defs/ReadQuery"}}}"#,
            ),
        )),
        ..read(
            "graph.read",
            op::KNOWLEDGE_READ,
            P,
            "A scoped graph read (get, revision, history, search, context, relationships)",
        )
    },
    CommandSpec {
        agent: Some(Route::post(
            "/v1/agent/graph/commands",
            Body::GraphCommand,
            Params::Inline(
                r#"{"type":"object","additionalProperties":false,"required":["commands"],"properties":{"operation_id":{"type":"string","format":"uuid"},"reason":{"type":"string","minLength":1,"maxLength":4096},"commands":{"type":"array","minItems":1,"maxItems":16,"items":{"$ref":"protocol/agent-access/v1/schema.json#/$defs/GraphCommand"}}}}"#,
            ),
        )),
        ..mutation(
            "graph.command",
            op::KNOWLEDGE_AUTHOR,
            P,
            "Durable graph intent: findings, corrections, relationships, proposals",
        )
    },
];
