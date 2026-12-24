//! Questions, waits and conversation messages.
use super::*;

pub(super) const COMMANDS: &[CommandSpec] = &[

    read(
        "supervisor.inspect",
        "supervisor.control",
        TargetRule::Own,
        "Read a supervisor's session, unread inbox, notes, recent actions and terminal tail (global supervisor and owner)",
    ).with_owner(Some(Route::get(
        "/api/supervisors/{id}/inspect",
        &[("id", "conversation_id")],
    ))),

    // A project supervisor reaches it for its own conversation only
    // (aq-supervisor-control `owner/activity.rs`).
    read(
        "supervisor.activity",
        "dashboard.read",
        TargetRule::Own,
        "What a supervisor is doing now (reading, thinking, running_tool, working, idle, disconnected or unknown), its freshness, and the names of its newest commands; never terminal content, arguments or message text (owner, global supervisor, and a project supervisor for its own conversation)",
    ).with_owner(Some(Route::get(
        "/api/supervisors/{id}/activity",
        &[("id", "conversation_id")],
    ))),

    // The dashboard supervisor Inbox, Actions and Notes tabs (aq-supervisor-control
    // `panes.rs`). Owner reads; the bridge refuses a project supervisor because
    // the paths name no project.
    read(
        "supervisor.inbox",
        "supervisor.control",
        TargetRule::Own,
        "Page a supervisor's mailbox, newest first, as message.inbox holds it (owner mail and internal mail): resolved sender, time, thread, subject line, body (cut at 2048 bytes and flagged body_truncated), attachment names, read state, and delivery and acknowledgment as separate facts; never marks mail read (global supervisor and owner)",
    ).with_owner(Some(Route::get(
        "/api/supervisors/{id}/inbox",
        &[("id", "conversation_id")],
    ))),
    read(
        "supervisor.inbox.body",
        "supervisor.control",
        TargetRule::Own,
        "A bounded chunk of one message body of a supervisor's mailbox, from offset (default 0) for at most max_bytes (1024 to 16384, default 16384, so the whole body); never marks it read (global supervisor and owner)",
    ).with_owner(Some(Route::get(
        "/api/supervisors/{id}/inbox/{message_id}",
        &[("id", "conversation_id")],
    ))),
    read(
        "supervisor.actions",
        "supervisor.control",
        TargetRule::Own,
        "Page the commands a supervisor issued, newest first: command, target, time and outcome (ok, refused, failed or running) (global supervisor and owner)",
    ).with_owner(Some(Route::get(
        "/api/supervisors/{id}/actions",
        &[("id", "conversation_id")],
    ))),
    read(
        "supervisor.notes",
        "supervisor.control",
        TargetRule::Own,
        "A supervisor's notes: the latest copy of its notes.md, as one item, or none before it wrote any (global supervisor and owner)",
    ).with_owner(Some(Route::get(
        "/api/supervisors/{id}/notes",
        &[("id", "conversation_id")],
    ))),

    owner_write(
        "supervisor.nudge",
        "supervisor.control",
        "Send a nudge to a supervisor's internal inbox (global supervisor and owner)",
        post_route(
            "/api/supervisors/{id}/nudge",
            &[("id", "conversation_id")],
            r#"{"type":"object","additionalProperties":false,"required":["conversation_id","operation_id","body"],"properties":{"conversation_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"},"body":{"type":"string","minLength":1,"maxLength":16384}}}"#,
        ),
    ),

    owner_write(
        "supervisor.restart",
        "supervisor.control",
        "Request a proven stop and restart; resume context unless fresh is true (global supervisor and owner)",
        post_route(
            "/api/supervisors/{id}/restart",
            &[("id", "conversation_id")],
            r#"{"type":"object","additionalProperties":false,"required":["conversation_id","operation_id","fresh"],"properties":{"conversation_id":{"type":"string","format":"uuid"},"operation_id":{"type":"string","format":"uuid"},"fresh":{"type":"boolean"}}}"#,
        ),
    ),
    // A project supervisor reaches it for its own project only: the path
    // names the project (aq-supervisor-control `owner::names_only`).
    owner_write(
        "supervisor.escalate",
        op::MESSAGE_SEND,
        "Escalate a decision that is not yours to the global supervisor, naming the project, the task if any, and the decision needed (each call posts a message)",
        post_route(
            "/api/projects/{id}/escalations",
            &[("id", "project_id")],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","decision_needed"],"properties":{"project_id":{"type":"string","format":"uuid","description":"Your project's ID"},"task_id":{"type":"string","format":"uuid","description":"The task the decision is about, if any"},"decision_needed":{"type":"string","minLength":1,"maxLength":4096,"description":"The decision needed, and why it is not yours to make"}}}"#,
        ),
    ),
    // Global only: the path names no project, so the owner bridge refuses a
    // project supervisor. The supervisor routes are set in `catalog()`.
    owner_write(
        "supervisor.owner_escalate",
        op::MESSAGE_SEND,
        "Ask the owner for a decision that is theirs, naming the project, the task, the exact decision and revision, your choices and your recommendation. A decision_id that is no open AQ decision records a question (as question.ask) whose answer reaches your inbox; the owner gets one AQ notification and a Discord prompt with the choices as buttons. A retry with the same decision_id and revision sends nothing new; changed content needs a new revision. The answer reports a missing route; delivery is never approval (global supervisor and owner)",
        post_route(
            "/api/owner-escalations",
            &[],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","decision_id","revision","decision","choices","recommended_choice"],"properties":{"project_id":{"type":"string","format":"uuid"},"task_id":{"type":"string","format":"uuid","description":"The task the decision is about, if any"},"task_title":{"type":"string","minLength":1,"maxLength":120,"description":"Only with task_id"},"decision_id":{"type":"string","format":"uuid","description":"The decision ID of an open AQ owner question or startup exception, with its current revision. For a new decision, your stable ID: AQ records it as a question with your choices. Either way the owner answers from Discord buttons, a reply or AQ"},"revision":{"type":"integer","minimum":1,"description":"The decision's revision; raise it when the decision or choices change"},"decision":{"type":"string","minLength":1,"maxLength":600,"description":"The exact decision needed"},"choices":{"type":"array","minItems":2,"maxItems":10,"uniqueItems":true,"items":{"type":"string","minLength":1,"maxLength":200}},"recommended_choice":{"type":"string","minLength":1,"maxLength":200,"description":"One of choices"},"rationale":{"type":"string","minLength":1,"maxLength":300},"resolved":{"type":"boolean","default":false,"description":"true closes this decision revision once the owner answered"}}}"#,
        ),
    ),
    read(
        "supervisor.owner_escalation.show",
        "dashboard.read",
        TargetRule::Own,
        "One owner escalation's notification and delivery state: whether a Discord route exists, each delivery's status (failed, unknown, retrying or accepted with the Discord message ID that a reply refers to). Acceptance is not an owner answer (global supervisor and owner)",
    )
    .with_owner(Some(Route::get(
        "/api/owner-escalations/{decision_id}/revisions/{revision}",
        &[],
    ))),
    // A supervisor asks through the owner bridge (`supervisor_full_access`):
    // the path names the project, so a project supervisor reaches only its
    // own. The owner's answer reaches the asking supervisor's inbox.
    agent(
        mutation(
            "question.ask",
            op::QUESTION_ASK,
            TargetRule::Own,
            "Ask the owner a question, free text or one of 2-10 choices, optionally linked to one result revision; wait on it with question.show. A supervisor asks for a project (its own, for a project supervisor) with 2-10 choices and the one it recommends; the answer, a choice or the owner's free text, reaches its inbox",
        )
        .with_owner(Some(post_route(
            "/api/projects/{id}/owner-questions",
            &[("id", "project_id")],
            r#"{"type":"object","additionalProperties":false,"required":["project_id","operation_id","question","choices","recommended_choice"],"properties":{"project_id":{"type":"string","format":"uuid","description":"The project the decision is about (a project supervisor's own)"},"operation_id":{"type":"string","format":"uuid","description":"Retry with the same ID to ask once"},"task_id":{"type":"string","format":"uuid","description":"The task the decision is about, if any"},"task_title":{"type":"string","minLength":1,"maxLength":120,"description":"Only with task_id"},"question":{"type":"string","minLength":1,"maxLength":600,"description":"The exact decision needed"},"choices":{"type":"array","minItems":2,"maxItems":10,"uniqueItems":true,"items":{"type":"string","minLength":1,"maxLength":200},"description":"2-10 choices in display order; the owner may also answer in free text"},"recommended_choice":{"type":"string","minLength":1,"maxLength":200,"description":"One of choices"},"rationale":{"type":"string","minLength":1,"maxLength":300,"description":"Why you recommend it, briefly"},"workspace_approval":{"type":"object","additionalProperties":false,"required":["option_id","scope"],"description":"Bind one owner choice (c1..c10 in display order) to exact read-only workspace.binding.reapprove scope before presentation. Requires task_id; use question.answer option_id, then reapprove with the answered decision revision.","properties":{"option_id":{"type":"string","pattern":"^c([1-9]|10)$"},"scope":{"type":"object","additionalProperties":false,"required":["home_project_id","task_id","workspace_id","target_project_id","target_project_revision","access"],"properties":{"home_project_id":{"type":"string","format":"uuid"},"task_id":{"type":"string","format":"uuid"},"workspace_id":{"type":"string","format":"uuid"},"target_project_id":{"type":"string","format":"uuid"},"target_project_revision":{"type":"integer","minimum":1},"access":{"enum":["read"]}}}}}}}"#,
        ))),
        Route::post(
            "/v1/agent/questions",
            Body::Versioned,
            Params::Inline(
                r#"{"type":"object","additionalProperties":false,"required":["operation_id","question"],"properties":{"operation_id":{"type":"string","format":"uuid"},"question":{"type":"string","minLength":1,"maxLength":4096},"options":{"type":"array","minItems":2,"maxItems":10,"description":"Choices in display order. Omit for default checkpoint actions or an ordinary free-text question. Custom checkpoint choices must declare approve. IDs are unique, and labels are unique ignoring case and surrounding space.","items":{"type":"object","additionalProperties":false,"required":["option_id","label"],"properties":{"checkpoint_action":{"description":"Meaning of this choice for the bound checkpoint. Each action may appear once.","enum":["approve","request_changes"]},"option_id":{"type":"string","pattern":"^[a-z0-9][a-z0-9_-]{0,63}$"},"label":{"type":"string","minLength":1,"maxLength":200,"description":"Button text, at most 200 UTF-8 bytes; recorded as the answer when chosen"}}}},"result":{"type":"object","additionalProperties":false,"required":["result_id","revision"],"description":"Link the question to one exact result revision of your project","properties":{"result_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{64}$"}}},"checkpoint":{"type":"object","additionalProperties":false,"required":["result_id","revision"],"description":"Bind the question to the result revision it asks the owner to review","properties":{"result_id":{"type":"string","format":"uuid"},"revision":{"type":"string","pattern":"^[0-9a-f]{64}$"},"signoff":{"enum":["comment","explicit"],"description":"comment (default): the supervisor may record approval from the owner's unambiguous Results comment; explicit: only the owner's answer approves"}}}}}"#,
            ),
        ),
    ),
    agent(
        read(
            "question.show",
            op::QUESTION_READ,
            TargetRule::Own,
            "One question, with the answer once recorded",
        )
        .with_owner(Some(Route::get(
            "/api/questions/decisions/{id}",
            &[("id", "decision_id")],
        ))),
        Route::post(
            "/v1/agent/questions/show",
            Body::Versioned,
            Params::Inline(
                r#"{"type":"object","additionalProperties":false,"required":["decision_id"],"properties":{"decision_id":{"type":"string","format":"uuid"}}}"#,
            ),
        ),
    ),
    owner(
        "question.list",
        op::QUESTION_READ,
        "Open and answered agent questions",
        "/api/questions/decisions",
    ),
    CommandSpec {
        agent: Some(Route::post(
            "/v1/agent/waits/register",
            Body::Params,
            Params::Ref("crates/aq-lifecycle-api/artifacts/request.schema.json"),
        )),
        ..mutation(
            "wait.register",
            op::WAIT_REGISTER,
            TargetRule::Own,
            "Register an H4 wait for this attempt (a sealed lifecycle request)",
        )
    },
    CommandSpec {
        agent: Some(Route::post(
            "/v1/agent/waits/inspect",
            Body::Params,
            Params::Ref("crates/aq-lifecycle-api/artifacts/request.schema.json"),
        )),
        ..read(
            "wait.inspect",
            op::WAIT_READ,
            TargetRule::Own,
            "Inspect this attempt's wait (a sealed lifecycle request)",
        )
    },
    CommandSpec {
        agent: Some(Route::post(
            "/v1/agent/waits/ack",
            Body::Params,
            Params::Ref("crates/aq-lifecycle-api/artifacts/request.schema.json"),
        )),
        ..mutation(
            "wait.ack",
            op::WAIT_ACK,
            TargetRule::Own,
            "Acknowledge a continuation (a sealed lifecycle request)",
        )
    },
    agent(
        owner(
            "wait.list",
            op::WAIT_READ,
            "Registered waits (an agent's own attempt's)",
            "/api/waits",
        ),
        Route::post(
            "/v1/agent/waits/list",
            Body::Versioned,
            Params::Inline(r#"{"type":"object","additionalProperties":false}"#),
        ),
    ),
    agent(
        read(
            "wait.show",
            op::WAIT_READ,
            TargetRule::Own,
            "One registered wait (an agent's own attempt's)",
        )
        .with_owner(Some(Route::get("/api/waits/{wait_id}", &[]))),
        Route::post(
            "/v1/agent/waits/show",
            Body::Versioned,
            Params::Inline(
                r#"{"type":"object","additionalProperties":false,"required":["wait_id"],"properties":{"wait_id":{"type":"string","format":"uuid"}}}"#,
            ),
        ),
    ),
    CommandSpec {
        owner: Some(Route::post(
            "/api/messages/send",
            Body::Params,
            Params::Ref("protocol/agent-access/v1/schema.json#/$defs/MessageSend"),
        )),
        agent: Some(Route::post(
            "/v1/agent/messages/send",
            Body::Params,
            Params::Ref("protocol/agent-access/v1/schema.json#/$defs/MessageSend"),
        )),
        ..mutation(
            "message.send",
            op::MESSAGE_SEND,
            TargetRule::Mailbox("recipient"),
            "Send mail to a task, session or supervisor mailbox",
        )
    },
    CommandSpec {
        owner: Some(Route::post(
            "/api/messages/inbox",
            Body::Params,
            Params::Ref("protocol/agent-access/v1/schema.json#/$defs/MessageInbox"),
        )),
        agent: Some(Route::post(
            "/v1/agent/messages/inbox",
            Body::Params,
            Params::Ref("protocol/agent-access/v1/schema.json#/$defs/MessageInbox"),
        )),
        ..read(
            "message.inbox",
            op::MESSAGE_READ,
            TargetRule::Mailbox("recipient"),
            "A mailbox page",
        )
    },
    CommandSpec {
        agent: Some(Route::post(
            "/v1/agent/messages/body",
            Body::Params,
            Params::Ref("protocol/agent-access/v1/schema.json#/$defs/MessageBodyRequest"),
        )),
        ..read(
            "message.body",
            op::MESSAGE_READ,
            TargetRule::Mailbox("recipient"),
            "One message body, in bounded chunks",
        )
    },
    CommandSpec {
        agent: Some(Route::post(
            "/v1/agent/messages/ack",
            Body::Params,
            Params::Ref("protocol/agent-access/v1/schema.json#/$defs/MessageAck"),
        )),
        ..mutation(
            "message.ack",
            op::MESSAGE_ACK,
            TargetRule::Mailbox("recipient"),
            "Acknowledge a message as received or read",
        )
    },
    read(
        "conversation.messages",
        op::MESSAGE_READ,
        TargetRule::Own,
        "A conversation's messages",
    )
    .with_owner(Some(Route::get(
        "/api/human/conversations/{conversation}/messages",
        &[("conversation", "conversation_id")],
    ))),
    read(
        "conversation.read_marker",
        op::MESSAGE_READ,
        TargetRule::Own,
        "A conversation's read marker",
    )
    .with_owner(Some(Route::get(
        "/api/human/conversations/{conversation}/read-marker",
        &[("conversation", "conversation_id")],
    ))),
    read(
        "conversation.operation",
        op::MESSAGE_READ,
        TargetRule::Own,
        "A conversation send operation",
    )
    .with_owner(Some(Route::get(
        "/api/human/conversations/{conversation}/operations/{operation}",
        &[
            ("conversation", "conversation_id"),
            ("operation", "operation_id"),
        ],
    ))),
];
