use super::*;

/// Epic research-loops: the owner starts a research loop. A supervisor
/// reaches it through the owner bridge, which admits the global supervisor
/// and a project supervisor for its own project only (the route names the
/// project).
pub(super) const COMMAND: CommandSpec = {
    const PARAMS: &str = r#"{
        "type":"object","additionalProperties":false,
        "required":["project_id","source_id","direction"],
        "properties":{
            "project_id":{"type":"string","format":"uuid"},
            "source_id":{"type":"string","minLength":1,"maxLength":128,"description":"The registered playbook source that is the loop's policy"},
            "direction":{"enum":["higher_is_better","lower_is_better"],"description":"Which way the loop's scores improve"}
        }
    }"#;
    owner_write(
        "research.loop.start",
        "project.admin",
        "Start a research loop for a project: its policy source runs one round per aq.research.round_started, and round 1 starts now. Answers {loop}. Available to the owner and the global supervisor, and to a project supervisor for its own project",
        post_route(
            "/api/projects/{project}/research/loops",
            &[("project", "project_id")],
            PARAMS,
        ),
    )
};
