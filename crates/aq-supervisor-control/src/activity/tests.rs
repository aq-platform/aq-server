use super::*;
use serde_json::json;

const NOW: i64 = 10_000_000;
const STALE: i64 = 120_000;
const INSTANCE: Uuid = Uuid::from_u128(11);

fn session(phase: &str, heartbeat: i64, idle: Option<i64>) -> SessionFacts {
    SessionFacts {
        instance_id: INSTANCE,
        phase: phase.into(),
        heartbeat_at_ms: heartbeat,
        started_at_ms: NOW - STALE * 4,
        idle_since_ms: idle,
    }
}
fn busy() -> SessionFacts {
    session("running", NOW - 1_000, None)
}
fn idle() -> SessionFacts {
    session("running", NOW - 1_000, Some(NOW - 30_000))
}
fn action(command: &str, at: i64) -> ActionFact {
    ActionFact {
        command: command.into(),
        at_ms: at,
        allowed: true,
        completion: Completion::NotTracked,
    }
}
fn native(kind: NativeKind, at: i64) -> NativeEvent {
    NativeEvent {
        instance_id: INSTANCE,
        at_ms: at,
        kind,
    }
}
fn derived(
    s: Option<&SessionFacts>,
    actions: &[ActionFact],
    native: Option<&NativeEvent>,
) -> Derived {
    derive(&Facts {
        now_ms: NOW,
        heartbeat_stale_ms: STALE,
        enabled: true,
        session: s,
        actions,
        native,
        input_consumed_at_ms: None,
        posted_at_ms: None,
    })
}
fn scope() -> SupervisorScope {
    SupervisorScope {
        kind: SupervisorScopeKind::ProjectSupervisor,
        conversation_id: Uuid::from_u128(1),
        project_id: Some(Uuid::from_u128(2)),
    }
}

#[test]
fn reading_needs_observed_input_consumption() {
    let s = busy();
    // A busy heartbeat alone is only `working`.
    let d = derived(Some(&s), &[], None);
    assert_eq!(
        (d.activity, d.source),
        (State::Working, ActivitySource::Heartbeat)
    );
    // Admission alone proves neither delivery nor consumption, even for a
    // command that normally reads input (it could fail or return no messages).
    for read in ["message.inbox", "message.body"] {
        let d = derived(Some(&s), &[action(read, NOW - 2_000)], None);
        assert_eq!(d.activity, State::Working, "{read}");
    }
    let observed = |session, at| {
        derive(&Facts {
            now_ms: NOW,
            heartbeat_stale_ms: STALE,
            enabled: true,
            session: Some(session),
            actions: &[],
            native: None,
            input_consumed_at_ms: Some(at),
            posted_at_ms: None,
        })
    };
    let d = observed(&s, NOW - 2_000);
    assert_eq!(d.activity, State::Reading);
    assert_eq!(d.source, ActivitySource::Inferred);
    assert_eq!(d.observed_at_ms, Some(NOW - 2_000));
    assert_eq!(d.tool_name, None);
    assert_eq!(
        observed(&s, NOW - READ_HOLD_MS - 1).activity,
        State::Working
    );
    assert_eq!(observed(&idle(), NOW - 2_000).activity, State::Idle);
}

#[test]
fn thinking_comes_only_from_a_native_event() {
    let s = busy();
    let commands = [action("task.show", NOW - 500)];
    for (actions, native) in [(&[][..], None), (&commands[..], None)] {
        assert_ne!(derived(Some(&s), actions, native).activity, State::Thinking);
    }
    let thinking = native(NativeKind::Thinking, NOW - 300);
    let d = derived(Some(&s), &commands, Some(&thinking));
    assert_eq!(d.activity, State::Thinking);
    assert_eq!(d.source, ActivitySource::NativeEvent);
    assert_eq!(d.observed_at_ms, Some(NOW - 300));
    // Another instance's event, or one before the idle heartbeat, does not count.
    let mut foreign = native(NativeKind::Thinking, NOW - 300);
    foreign.instance_id = Uuid::from_u128(99);
    assert_eq!(
        derived(Some(&s), &[], Some(&foreign)).activity,
        State::Working
    );
    let before_idle = native(NativeKind::Thinking, NOW - 2_000);
    assert_eq!(
        derived(Some(&idle()), &[], Some(&before_idle)).activity,
        State::Idle
    );
    // A newer command supersedes an older native event.
    let older = native(NativeKind::Thinking, NOW - 900);
    let d = derived(Some(&s), &commands, Some(&older));
    assert_eq!(
        (d.activity, d.source),
        (State::Working, ActivitySource::Inferred)
    );
}

#[test]
fn running_tool_names_only_allowlisted_tools() {
    let s = busy();
    let tool = native(NativeKind::Tool("task.show".into()), NOW - 100);
    let d = derived(Some(&s), &[], Some(&tool));
    assert_eq!(d.activity, State::RunningTool);
    assert_eq!(d.tool_name.as_deref(), Some("task.show"));
    for name in ["Bash", "rm -rf /tmp/x", "message.send --body secret", ""] {
        let tool = native(NativeKind::Tool(name.into()), NOW - 100);
        let d = derived(Some(&s), &[], Some(&tool));
        assert_eq!(d.activity, State::Working, "{name}");
        assert_eq!(d.tool_name, None, "{name}");
    }
    // An in-flight gh proxy call records its exit code when it finishes.
    let mut gh = action("gh", NOW - 5_000);
    gh.completion = Completion::Running;
    let d = derived(Some(&s), &[gh.clone()], None);
    assert_eq!(d.activity, State::RunningTool);
    assert_eq!(d.tool_name.as_deref(), Some("gh"));
    assert_eq!(d.source, ActivitySource::Inferred);
    gh.completion = Completion::Exited(0);
    let d = derived(Some(&s), &[gh.clone()], None);
    assert_eq!((d.activity, d.tool_name), (State::Working, None));
    // An unfinished call past the freshness window is not kept alive.
    gh.completion = Completion::Running;
    gh.at_ms = NOW - STALE - 1;
    assert_eq!(derived(Some(&s), &[gh], None).activity, State::Working);
    // AQ commands record no completion: never `running_tool`.
    let d = derived(Some(&s), &[action("task.show", NOW - 100)], None);
    assert_eq!((d.activity, d.tool_name), (State::Working, None));
}

#[test]
fn falls_back_to_working_or_unknown_without_reliable_signals() {
    for phase in ["starting", "restarting"] {
        let s = session(phase, NOW - 1_000, None);
        let d = derived(Some(&s), &[action("message.inbox", NOW - 10)], None);
        assert_eq!(
            (d.activity, d.source, d.freshness),
            (
                State::Working,
                ActivitySource::Heartbeat,
                ActivityFreshness::Fresh
            )
        );
    }
    let s = busy();
    let d = derived(Some(&s), &[], None);
    assert_eq!(d.observed_at_ms, Some(s.heartbeat_at_ms));
    assert_eq!(d.fresh_until_ms, Some(s.heartbeat_at_ms + STALE));
    let stale = session("running", NOW - STALE - 1, None);
    let d = derived(Some(&stale), &[action("message.inbox", NOW - 10)], None);
    assert_eq!(
        (d.activity, d.freshness),
        (State::Unknown, ActivityFreshness::Stale)
    );
}

#[test]
fn idle_after_a_post_or_an_idle_heartbeat() {
    let i = idle();
    let d = derived(Some(&i), &[], None);
    assert_eq!(
        (d.activity, d.source, d.observed_at_ms),
        (State::Idle, ActivitySource::Heartbeat, Some(NOW - 30_000))
    );
    let s = busy();
    // Admission is not a post; a failed post must not invent an idle state.
    assert_eq!(
        derived(Some(&s), &[action("supervisor.post", NOW - 200)], None).activity,
        State::Working
    );
    let posted = |at| {
        derive(&Facts {
            now_ms: NOW,
            heartbeat_stale_ms: STALE,
            enabled: true,
            session: Some(&s),
            actions: &[],
            native: None,
            input_consumed_at_ms: None,
            posted_at_ms: Some(at),
        })
    };
    let d = posted(NOW - 200);
    assert_eq!(
        (d.activity, d.source),
        (State::Idle, ActivitySource::Inferred)
    );
    // A later busy heartbeat wins: the CLI is still at work.
    let d = posted(NOW - 2_000);
    assert_eq!(
        (d.activity, d.source),
        (State::Working, ActivitySource::Heartbeat)
    );
    let native_idle = native(NativeKind::Idle, NOW - 100);
    assert_eq!(
        derived(Some(&s), &[], Some(&native_idle)).activity,
        State::Idle
    );
}

#[test]
fn stale_then_disconnected_when_heartbeats_lapse() {
    let at = |age| session("running", NOW - age, None);
    let fresh = derived(Some(&at(STALE)), &[], None);
    assert_eq!(fresh.freshness, ActivityFreshness::Fresh);
    let stale = derived(Some(&at(STALE + 1)), &[], None);
    assert_eq!(
        (stale.activity, stale.freshness),
        (State::Unknown, ActivityFreshness::Stale)
    );
    assert_eq!(stale.fresh_until_ms, Some(NOW - 1));
    let gone = derived(Some(&at(2 * STALE + 1)), &[], None);
    assert_eq!(
        (gone.activity, gone.freshness),
        (State::Disconnected, ActivityFreshness::Disconnected)
    );
    for phase in ["stopping", "stopped", "crashlooping", "garbled"] {
        let s = session(phase, NOW - 1, None);
        assert_eq!(
            derived(Some(&s), &[], None).activity,
            State::Disconnected,
            "{phase}"
        );
    }
    let none = derived(None, &[], None);
    assert_eq!(
        (none.activity, none.freshness, none.observed_at_ms),
        (State::Disconnected, ActivityFreshness::Disconnected, None)
    );
    let s = busy();
    let disabled = derive(&Facts {
        now_ms: NOW,
        heartbeat_stale_ms: STALE,
        enabled: false,
        session: Some(&s),
        actions: &[],
        native: None,
        input_consumed_at_ms: None,
        posted_at_ms: None,
    });
    assert_eq!(disabled.activity, State::Disconnected);
}

#[test]
fn recent_actions_are_bounded_newest_first_and_mapped() {
    let rows: Vec<Value> = (0..15)
        .map(|i| json!({"command":"task.show","recorded_at_ms":1000 - i,"decision":"allow","target":{}}))
        .collect();
    let actions: Vec<ActionFact> = rows.iter().filter_map(ActionFact::from_row).collect();
    let s = busy();
    let out = project_activity(
        &Facts {
            now_ms: NOW,
            heartbeat_stale_ms: STALE,
            enabled: true,
            session: Some(&s),
            actions: &actions,
            native: None,
            input_consumed_at_ms: None,
            posted_at_ms: None,
        },
        scope(),
    );
    assert_eq!(out.recent_actions.len(), RECENT_ACTIONS_MAX);
    let times: Vec<u64> = out.recent_actions.iter().map(|a| a.at_ms).collect();
    assert_eq!(times, (991..=1000).rev().collect::<Vec<u64>>());
    let cases = [
        (json!({"decision":"allow","target":{}}), ActionOutcome::Ok),
        (
            json!({"decision":"deny","reason_code":"owner_only","target":{}}),
            ActionOutcome::Refused,
        ),
        (
            json!({"decision":"allow","target":{"exit_code":0}}),
            ActionOutcome::Ok,
        ),
        (
            json!({"decision":"allow","target":{"exit_code":1}}),
            ActionOutcome::Failed,
        ),
        (
            json!({"decision":"allow","target":{"exit_code":null}}),
            ActionOutcome::Ok,
        ),
        (
            json!({"decision":"deny","target":{"exit_code":1}}),
            ActionOutcome::Refused,
        ),
    ];
    for (mut row, outcome) in cases {
        row["command"] = json!("gh");
        row["recorded_at_ms"] = json!(5);
        let a = ActionFact::from_row(&row).unwrap();
        assert_eq!(a.summary().outcome, outcome, "{row}");
    }
}

/// The only free text a response can carry is an allowlisted command name.
#[test]
fn responses_never_carry_terminal_content_arguments_or_message_text() {
    const SECRET: &str = "owner-said-ship-it";
    let rows = [
        json!({"command":"gh","recorded_at_ms":NOW - 100,"decision":"allow","target":{"argv":["pr","comment","--body",SECRET],"exit_code":null},"request_id":Uuid::from_u128(5)}),
        json!({"command":"message.send","recorded_at_ms":NOW - 200,"decision":"allow","target":{"kind":"mailbox","body":SECRET},"operation_id":Uuid::from_u128(6)}),
        json!({"command":format!("x {SECRET}"),"recorded_at_ms":NOW - 300,"decision":"deny","reason_code":"invalid_request","target":{}}),
    ];
    let actions: Vec<ActionFact> = rows.iter().filter_map(ActionFact::from_row).collect();
    let s = busy();
    let tool = native(NativeKind::Tool(format!("Bash {SECRET}")), NOW - 50);
    for native in [None, Some(&tool)] {
        let out = project_activity(
            &Facts {
                now_ms: NOW,
                heartbeat_stale_ms: STALE,
                enabled: true,
                session: Some(&s),
                actions: &actions,
                native,
                input_consumed_at_ms: None,
                posted_at_ms: None,
            },
            scope(),
        );
        let text = serde_json::to_string(&out).unwrap();
        for leak in [
            SECRET,
            "argv",
            "body",
            "target",
            "request_id",
            "operation_id",
        ] {
            assert!(!text.contains(leak), "{leak} in {text}");
        }
        assert!(!text.contains(&Uuid::from_u128(5).to_string()));
        let value = serde_json::to_value(&out).unwrap();
        let keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "activity",
                "api_version",
                "fresh_until_ms",
                "freshness",
                "observed_at_ms",
                "phase",
                "recent_actions",
                "scope",
                "server_time_ms",
                "session_instance_id",
                "source",
                "tool_name"
            ]
        );
        let names: Vec<Option<&str>> = out
            .recent_actions
            .iter()
            .map(|a| a.command_name.as_deref())
            .collect();
        assert_eq!(names, [Some("gh"), Some("message.send"), None]);
    }
}

#[test]
fn the_allowlist_is_the_registry_and_the_gh_proxy() {
    for name in [
        "gh",
        "task.show",
        "message.inbox",
        "message.body",
        "supervisor.post",
        "supervisor.inspect",
        "supervisor.activity",
    ] {
        assert!(allowlisted(name), "{name}");
    }
    for name in ["Bash", "", "gh pr list", "task.show ", "unknown.command"] {
        assert!(!allowlisted(name), "{name:?}");
    }
}

#[test]
fn observations_from_before_the_current_session_do_not_describe_it() {
    let mut s = busy();
    s.started_at_ms = NOW - 500;
    let mut gh = action("gh", NOW - 600);
    gh.completion = Completion::Running;
    let thinking = native(NativeKind::Thinking, NOW - 600);
    let d = derive(&Facts {
        now_ms: NOW,
        heartbeat_stale_ms: STALE,
        enabled: true,
        session: Some(&s),
        actions: &[gh],
        native: Some(&thinking),
        input_consumed_at_ms: Some(NOW - 600),
        posted_at_ms: Some(NOW - 600),
    });
    assert_eq!(
        (d.activity, d.source),
        (State::Working, ActivitySource::Heartbeat)
    );
}
