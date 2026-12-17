//! Task agents start and observe runs in their own project (spec 0023 S7).
use super::*;

pub(super) const COMMANDS: &[CommandSpec] = &[
    agent(
        mutation(
            "playbook.run.start",
            op::PLAYBOOK_START,
            P,
            "Start a playbook in the task's project",
        ),
        post_route(
            "/v1/agent/playbooks/start",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["playbook_id"],"properties":{"playbook_id":{"type":"string"},"entry":{"type":"string"},"input":{},"operation_id":{"type":"string","format":"uuid"}}}"#,
        ),
    ),
    agent(
        read(
            "playbook.run.show",
            op::PLAYBOOK_SHOW,
            P,
            "Show a run in the task's project",
        ),
        post_route(
            "/v1/agent/playbooks/show",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["run_id"],"properties":{"run_id":{"type":"string"}}}"#,
        ),
    ),
    agent(
        read(
            "playbook.run.wait",
            op::PLAYBOOK_WAIT,
            P,
            "Wait for a run's outcome and output",
        ),
        post_route(
            "/v1/agent/playbooks/wait",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["run_id","timeout_ms"],"properties":{"run_id":{"type":"string"},"timeout_ms":{"type":"integer","minimum":0}}}"#,
        ),
    ),
];
