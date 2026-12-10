//! The static catalog: reads, agent commands and the non-owner routes of
//! action kinds. Mutations that are `ActionKind`s are added by `Registry::new`.
use super::{Body, CommandSpec, Kind, Params, ReplacedBy, Route, TargetRule};
use aq_agent_grants::op;

const fn read(
    name: &'static str,
    grant: &'static str,
    target: TargetRule,
    summary: &'static str,
) -> CommandSpec {
    CommandSpec {
        kind: Kind::Read,
        ..mutation(name, grant, target, summary)
    }
}

impl CommandSpec {
    const fn with_owner(mut self, route: Option<Route>) -> Self {
        self.owner = route;
        self
    }
}

const fn agent(mut c: CommandSpec, route: Route) -> CommandSpec {
    c.agent = Some(route);
    c
}
const fn mutation(
    name: &'static str,
    grant: &'static str,
    target: TargetRule,
    summary: &'static str,
) -> CommandSpec {
    CommandSpec {
        name,
        kind: Kind::Mutation,
        grant: Some(grant),
        target,
        summary,
        owner: None,
        supervisor: None,
        agent: None,
        replaced_by: None,
    }
}

/// An owner mutation served by its own REST route. Its body supplies the idempotency key.
const fn owner_write(
    name: &'static str,
    grant: &'static str,
    summary: &'static str,
    route: Route,
) -> CommandSpec {
    mutation(name, grant, TargetRule::Own, summary).with_owner(Some(route))
}

const fn post_route(
    path: &'static str,
    rename: &'static [(&'static str, &'static str)],
    params: &'static str,
) -> Route {
    Route {
        method: "POST",
        path,
        body: Body::Params,
        params: Params::Inline(params),
        rename,
    }
}

/// [`owner_write`] for a route that is a `PUT` or a `DELETE`.
const fn with_method(mut c: CommandSpec, method: &'static str) -> CommandSpec {
    if let Some(mut route) = c.owner {
        route.method = method;
        c.owner = Some(route);
    }
    c
}
const fn get(path: &'static str) -> Option<Route> {
    Some(Route::get(path, &[]))
}

const fn owner(
    name: &'static str,
    grant: &'static str,
    summary: &'static str,
    path: &'static str,
) -> CommandSpec {
    read(name, grant, TargetRule::Own, summary).with_owner(get(path))
}
const P: TargetRule = TargetRule::Project("project_id");
const T: TargetRule = TargetRule::Task("task_id");
const TASK: &[(&str, &str)] = &[("project", "project_id"), ("node", "task_id")];
const KNOW: &[(&str, &str)] = &[("project", "project_id"), ("node", "node_id")];
const PROJ: &[(&str, &str)] = &[("project", "project_id")];

/// An agent's task read: an optional `task_id` (the attempt's own task when
/// omitted) and `project_id` (the attempt's project), plus `extra` fields.
macro_rules! task_params {
    ($extra:literal) => {
        concat!(
            r#"{"type":"object","additionalProperties":false,"properties":{"task_id":{"type":"string","format":"uuid","description":"Omitted: the attempt's own task"},"project_id":{"type":"string","format":"uuid","description":"Omitted: the attempt's project; another is refused"}"#,
            $extra,
            "}}"
        )
    };
}

mod automation;
mod collaboration;
mod dashboard;
mod identity;
mod operations;
#[cfg(feature = "research_loops")]
mod project_execution;
mod results;
mod settings;
mod tasks;

pub fn catalog() -> Vec<CommandSpec> {
    let mut commands = [
        identity::COMMANDS,
        tasks::COMMANDS,
        collaboration::COMMANDS,
        results::COMMANDS,
        dashboard::COMMANDS,
        operations::COMMANDS,
        automation::COMMANDS,
    ]
    .concat();
    commands.extend(settings::commands());
    commands.extend(operations::held_slot_diagnostics());
<<<<<<< HEAD
    #[cfg(feature = "research_loops")]
    commands.push(project_execution::COMMAND);
=======
>>>>>>> refs/remotes/central/main
    commands.extend(operations::receipt_recoveries());
    // Every supervisor lists projects here, with full access too.
    for c in commands.iter_mut().filter(|c| c.name == "project.list") {
        c.supervisor = c.owner.map(|owner| Route {
            path: "/v1/supervisor/projects",
            ..owner
        });
    }

    {
        let post = supervisor_inbox(&mut commands);
        commands.extend(post);
    }
    // Global only: a project supervisor reaches this bridge path and the bridge
    // refuses it (the request names no project of its own).

    for c in commands
        .iter_mut()
        .filter(|c| c.name == "platform.diagnostics")
    {
        c.supervisor = c.owner.map(|owner| Route {
            path: "/v1/supervisor/owner/api/platform/diagnostics",
            ..owner
        });
    }
    // Global only, as platform.diagnostics: the bridge refuses a project
    // supervisor because these paths name no project.
    for c in commands.iter_mut() {
        let path = match c.name {
            "supervisor.owner_escalate" => "/v1/supervisor/owner/api/owner-escalations",
            "supervisor.owner_escalation.show" => {
                "/v1/supervisor/owner/api/owner-escalations/{decision_id}/revisions/{revision}"
            }
            _ => continue,
        };
        c.supervisor = c.owner.map(|owner| Route { path, ..owner });
    }
    #[cfg(feature = "project_environments")]
    commands.extend(environments());
    for command in &mut commands {
        let path = match command.name {
            "result.list" => "/v1/supervisor/read/api/human/results",
            "result.feed" => "/v1/supervisor/read/api/v1/results",
            "result.show" => "/v1/supervisor/read/api/human/results/{id}/revisions/{revision}",
            "result.detail" => "/v1/supervisor/read/api/v1/results/{id}/revisions/{revision}",
            "attempt.show" => "/v1/supervisor/read/api/execution/attempts/{id}",
            // Evidence routes use ownership in storage. Other full-access
            // reads retain their existing paths through the owner bridge.
            #[cfg(feature = "supervisor_full_access")]
            _ => continue,
            #[cfg(not(feature = "supervisor_full_access"))]
            name => match name {
                "task.list" => "/v1/supervisor/read/api/human/projects/{project}/tasks",
                "task.show" => "/v1/supervisor/read/api/human/projects/{project}/tasks/{node}",
                "task.graph.show" => {
                    "/v1/supervisor/read/api/human/projects/{project}/tasks/{node}/graph"
                }
                "task.work" => "/v1/supervisor/read/api/human/projects/{project}/tasks/{node}/work",
                "task.history" => {
                    "/v1/supervisor/read/api/human/projects/{project}/tasks/{node}/history"
                }
                "task.summary" => {
                    "/v1/supervisor/read/api/human/projects/{project}/tasks/{node}/summary"
                }
                "comment.list" => {
                    "/v1/supervisor/read/api/human/projects/{project}/tasks/{node}/comments"
                }
                "knowledge.list" => "/v1/supervisor/read/api/human/projects/{project}/knowledge",
                "knowledge.show" => {
                    "/v1/supervisor/read/api/human/projects/{project}/knowledge/{node}"
                }
                _ => continue,
            },
        };
        if let Some(owner) = command.owner {
            command.supervisor = Some(Route { path, ..owner });
        }
    }
    settings::deprecate(&mut commands);
    commands
}

/// Long-running supervisors P2: a supervisor reads and acknowledges its own
/// inbox with `message.inbox`, `message.body` and `message.ack` (its own routes
/// on the supervisor listener, not the owner bridge, so it reaches no other
/// supervisor's inbox), posts to the conversation the owner reads with
/// `supervisor.post`, and asks for its own renewal with `supervisor.renew`.
fn supervisor_inbox(commands: &mut [CommandSpec]) -> [CommandSpec; 2] {
    for c in commands.iter_mut() {
        let path = match c.name {
            "message.send" => "/v1/supervisor/messages/send",
            "message.inbox" => "/v1/supervisor/inbox",
            "message.body" => "/v1/supervisor/inbox/body",
            "message.ack" => "/v1/supervisor/inbox/ack",
            _ => continue,
        };
        c.supervisor = c.agent.map(|agent| Route { path, ..agent });
        if c.name == "message.inbox" {
            // Owner chat and internal mail have independent cursor streams.
            // Only the supervisor route uses a packed decimal pair.
            c.supervisor = Some(post_route(
                path,
                &[],
                r#"{"type":"object","additionalProperties":false,"required":["recipient","after","limit"],"properties":{"recipient":{"$ref":"protocol/agent-access/v1/schema.json#/$defs/MailboxRecipient"},"after":{"type":"string","pattern":"^(0|[1-9][0-9]{0,38})$","description":"Opaque next_cursor from the prior page; 0 starts with owner mail"},"thread_id":{"type":["string","null"],"format":"uuid"},"unread_only":{"type":"boolean","default":false},"limit":{"type":"integer","minimum":1,"maximum":32}}}"#,
            ));
        }
    }
    let mut post = mutation(
        "supervisor.post",
        op::MESSAGE_SEND,
        TargetRule::Own,
        "Post a message to your own conversation, where the owner reads it; nothing else you do reaches the owner chat (each call posts a message)",
    );
    post.supervisor = Some(post_route(
        "/v1/supervisor/post",
        &[],
        r#"{"type":"object","additionalProperties":false,"required":["body"],"properties":{"operation_id":{"type":"string","format":"uuid","description":"Retry with the same ID to post once"},"message_id":{"type":"string","format":"uuid","description":"Omitted: derived from the operation ID"},"body":{"type":"string","minLength":1,"maxLength":16384,"description":"What the owner should read"}}}"#,
    ));
    // The credential names the caller, so a supervisor renews only itself.
    let mut renew = mutation(
        "supervisor.renew",
        "supervisor.control",
        TargetRule::Own,
        "Ask for your own fresh start, with an empty context, at your next idle point; update notes.md first",
    );
    renew.supervisor = Some(post_route(
        "/v1/supervisor/renew",
        &[],
        r#"{"type":"object","additionalProperties":false,"required":["operation_id"],"properties":{"operation_id":{"type":"string","format":"uuid","description":"Retry with the same ID to ask once"}}}"#,
    ));
    [post, renew]
}

/// Spec 0017 §6.2: an agent tries a recipe of its project. The node's channel
/// proxy commits and pushes the workspace to the task's branch and adds the
/// pushed `commit` to the body; a request without one (this surface, or an
/// older node) is refused with `workspace_not_pushed`. `commit` is not a
/// param: only the node names it, and `forward` refuses one.
#[cfg(feature = "project_environments")]
fn environments() -> [CommandSpec; 2] {
    let mut queue = mutation(
        "environment.try",
        op::ENVIRONMENT_TRY,
        P,
        "Build an environment recipe from the task's pushed head on a builder and run one command in the result; answers the job id to poll",
    );
    queue.agent = Some(Route::post(
        "/v1/agent/environments/try",
        Body::Versioned,
        Params::Inline(
            r#"{"type":"object","additionalProperties":false,"required":["name"],"properties":{"project_id":{"type":"string","format":"uuid","description":"Omitted: the attempt's project; another is refused"},"name":{"type":"string","pattern":"^[a-z0-9][a-z0-9-]{0,63}$","description":"The recipe .aq/environments/<name>.md"},"run":{"type":"string","minLength":1,"description":"One shell command to run in the built image; at most environment_limits.max_arg_bytes"}}}"#,
        ),
    ));
    let show = agent(
        read(
            "environment.job.show",
            op::ENVIRONMENT_TRY,
            P,
            "One of the project's try jobs: its state (queued, claimed, completed) and, once completed, the builder's result",
        ),
        Route::get("/v1/agent/environments/try/{job_id}", &[]),
    );
    [queue, show]
}
