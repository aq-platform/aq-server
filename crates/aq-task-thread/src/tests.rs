use super::*;

fn thread(n: usize, body: &str) -> Thread {
    Thread {
        comments: (0..n)
            .map(|i| Comment {
                at: format!("2026-11-06T10:00:{i:02}Z"),
                author: "owner".into(),
                body: body.into(),
            })
            .collect(),
        more_comments: false,
        questions: vec![Question {
            decision_id: Uuid::from_u128(1),
            state: "answered".into(),
            question: "Should the notes include the deprecated API?".into(),
            answer: Some("No, leave it out.".into()),
        }],
        messages: vec![Message {
            at: "2026-11-06T11:00:00Z".into(),
            sender: "owner".into(),
            body: "AQ answer to your question".into(),
        }],
        commands: vec![
            "whoami".into(),
            "comment.list".into(),
            "task.comment.add".into(),
        ],
    }
}

#[test]
fn renders_every_section_with_the_policy_label_and_commands() {
    let text = render(&thread(2, "Found the checklist."), BUDGET_BYTES).unwrap();
    assert!(text.starts_with(HEADER));
    for part in [
        "### Comments",
        "Found the checklist.",
        "decision 00000000-0000-0000-0000-000000000001 (answered)",
        "Answer: No, leave it out.",
        "### Unread task mail",
        "`aq question show <decision_id>`",
        "whoami, comment.list, task.comment.add",
    ] {
        assert!(text.contains(part), "{part}\n{text}");
    }
    assert!(!text.contains("left out"));
}

#[test]
fn commands_name_the_channel_without_assuming_the_cli_binary() {
    let text = render(&thread(1, "note"), BUDGET_BYTES).unwrap();
    assert!(text.contains(CHANNEL_FALLBACK), "{text}");
    assert!(text.contains("http://aq/api/v1/commands/<name>"), "{text}");
    assert!(!text.contains("/opt/aq/bin/aq"), "{text}");
    assert!(!text.contains("command is available"), "{text}");
}

#[test]
fn stays_within_budget_and_says_when_it_truncates() {
    let long = "x".repeat(5000);
    let text = render(&thread(40, &long), BUDGET_BYTES).unwrap();
    assert!(text.len() <= BUDGET_BYTES, "{}", text.len());
    assert!(text.contains("left out to fit the startup budget"));
    assert!(
        text.contains("x..."),
        "a long body is clipped, not dropped whole"
    );
    assert!(
        text.ends_with("whoami, comment.list, task.comment.add"),
        "the command list survives"
    );
    for budget in [200, 600, 2048] {
        assert!(render(&thread(10, &long), budget).unwrap().len() <= budget);
    }
}

#[test]
fn clip_respects_character_boundaries() {
    let (s, cut) = clip(&"é".repeat(600), 101);
    assert!(cut && s.len() <= 101 && s.ends_with("..."));
    assert_eq!(clip("  short  ", 10), ("short".to_string(), false));
    assert!(render(&Thread::default(), BUDGET_BYTES).is_none());
}

#[test]
fn older_comments_are_counted_and_left_to_the_pointer() {
    let body = "y".repeat(900);
    let t = thread(20, &body);
    let text = render(&t, 4096).unwrap();
    let shown = text.matches("owner: yyyy").count();
    assert!((1..20).contains(&shown), "{shown}");
    assert!(
        text.contains(&format!(
            "left out to fit the startup budget: {} comments",
            20 - shown
        )),
        "{text}"
    );
    assert!(text.contains("`aq comment list`"));
    // A roomy budget shows all of them and says nothing was left out.
    let all = render(&t, 64 * 1024).unwrap();
    assert_eq!(all.matches("owner: yyyy").count(), 20);
    assert!(!all.contains("left out"));
}

#[test]
fn omission_note_keeps_the_live_pointers_at_a_full_budget() {
    let mut t = Thread {
        comments: vec![Comment {
            at: "2026-11-29T10:00:00Z".into(),
            author: "owner".into(),
            body: "check failed\n".repeat(100),
        }],
        commands: vec!["comment.list".into(), "question.show".into()],
        ..Default::default()
    };
    let budget = render(&t, BUDGET_BYTES).unwrap().len();
    t.more_comments = true;
    let text = render(&t, budget).unwrap();
    assert!(text.len() <= budget);
    assert!(text.contains("left out to fit the startup budget"));
    assert!(text.ends_with(&t.footer()), "{text}");
}
