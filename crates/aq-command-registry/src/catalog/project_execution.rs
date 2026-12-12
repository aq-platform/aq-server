use super::*;

pub(super) const COMMAND: CommandSpec = {
    const PARAMS: &str = r#"{
        "type":"object","additionalProperties":false,
        "required":["project_id","enabled","priority","source","retention_handle"],
        "properties":{
            "project_id":{"type":"string","format":"uuid"},
            "enabled":{"type":"boolean"},
            "priority":{"type":"integer","minimum":-1000000,"maximum":1000000},
            "source":{"type":"object","oneOf":[
                {"type":"object","additionalProperties":false,"required":["kind","reference"],
                 "properties":{"kind":{"const":"named_ref"},"reference":{"type":"string"}}},
                {"type":"object","additionalProperties":false,"required":["kind","object"],
                 "properties":{"kind":{"const":"immutable"},"object":{"type":"object",
                    "additionalProperties":false,"required":["format","hex"],
                    "properties":{"format":{"enum":["sha1","sha256"]},"hex":{"type":"string"}}}}}
            ]},
            "retention_handle":{"type":"string","format":"uuid"},
            "placement":{"type":"object","description":"Placement preference and required capabilities"},
            "agent_grants":{"type":"object","description":"Project grant ceilings, additions and work-kind rules"}
        }
    }"#;
    CommandSpec {
        supervisor: Some(post_route("/v1/supervisor/project-execution", &[], PARAMS)),
        ..owner_write(
            "project.execution.set",
            "project.admin",
            "Set an execution policy for a bound project. The stored entry applies immediately and takes precedence over the vault entry. Available to the owner and the global supervisor",
            post_route("/api/project-execution", &[], PARAMS),
        )
    }
};
