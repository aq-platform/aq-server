use super::*;

#[test]
fn recovery_prefers_an_input_journal_over_a_stale_checkpoint() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let mut delivery = Delivery::default();
    delivery.save(root.path(), None).unwrap();
    let id = Uuid::new_v4();
    delivery.delivered_cursor = 12;
    delivery.inbox_cursor = 8;
    delivery.inputs.push(1000);
    delivery.last_input = Some(1000);
    delivery.save(root.path(), Some(id)).unwrap();
    let recovered = Delivery::read(root.path()).unwrap();
    assert_eq!(
        (recovered.delivered_cursor, recovered.inbox_cursor),
        (12, 8)
    );
    assert_eq!(recovered.inputs, [1000]);
    // Recovery itself never creates a paste record, for either possible side
    // of the crash (nothing pasted yet, or Enter already sent).
    assert!(!root.path().join("pastes").exists());
}

#[test]
fn rolling_hour_and_digest_boundaries_use_the_supplied_clock() {
    let limits = SupervisorLimits {
        inputs_per_hour: 2,
        digest_interval_ms: 100,
        ..Default::default()
    };
    let mut delivery = Delivery {
        inputs: vec![1000, 1050],
        last_input: Some(1050),
        ..Default::default()
    };
    assert!(delivery.throttled(&limits, 1149));
    assert!(!delivery.throttled(&limits, 1150));
    assert!(!delivery.throttled(&limits, 3_601_000));
    assert_eq!(delivery.inputs, [1050]);
    assert!(!delivery.throttled(
        &SupervisorLimits {
            inputs_per_hour: 0,
            ..limits
        },
        3_601_001
    ));
}

fn mail(owner: bool, sender: serde_json::Value) -> SessionMail {
    SessionMail {
        id: Uuid::new_v4(),
        cursor: 1,
        owner,
        sender,
        acknowledged: false,
    }
}

#[test]
fn owner_and_central_mail_skip_the_throttle_but_system_mail_waits() {
    let limits = SupervisorLimits {
        inputs_per_hour: 2,
        digest_interval_ms: 600_000,
        ..Default::default()
    };
    // The hourly budget is spent and the last input was a minute ago.
    let spent = || Delivery {
        inputs: vec![1_000, 61_000],
        last_input: Some(61_000),
        ..Default::default()
    };
    let now = 121_000;
    let owner = mail(true, serde_json::json!({"kind":"owner"}));
    let central = mail(false, serde_json::json!({"kind":"central_supervisor"}));
    let digest = mail(
        false,
        serde_json::json!({"kind":"system","component":"digest"}),
    );
    let worker = mail(false, serde_json::json!({"kind":"agent"}));
    assert!(spent().withheld(&limits, now, &[&digest]));
    assert!(spent().withheld(&limits, now, &[&worker, &digest]));
    assert!(!spent().withheld(&limits, now, &[&owner]));
    assert!(!spent().withheld(&limits, now, &[&central]));
    // A batch with one owner message is released whole.
    assert!(!spent().withheld(&limits, now, &[&digest, &owner]));
    // System mail still waits for the interval, then goes.
    assert!(spent().withheld(&limits, 61_000 + 599_999, &[&digest]));
    assert!(!spent().withheld(&limits, 61_000 + 600_000, &[&digest]));
}

fn page(bodies: &[&str]) -> mail_inbox::Page {
    mail_inbox::Page {
        messages: bodies
            .iter()
            .enumerate()
            .map(|(i, body)| {
                serde_json::json!({
                    "message_id": Uuid::new_v4(), "cursor": (i + 1).to_string(),
                    "sender": {"kind": if i == 0 { "owner" } else { "system" }},
                    "body": body, "attachments": [], "recipient": {"kind": if i == 0 { "global_supervisor" } else { "supervisor_inbox" }}
                })
            })
            .collect(),
        owner_cursor: 9,
        inbox_cursor: 11,
        has_more: false,
    }
}
fn decoded(page: &mail_inbox::Page) -> serde_json::Value {
    let line = inline_input(Uuid::nil(), page, INLINE_BODY_BYTES);
    assert!(line.chars().all(|c| !c.is_control()));
    serde_json::from_str(line.strip_prefix(INLINE_PREFIX).unwrap()).unwrap()
}

#[test]
fn mixed_batches_spend_the_shared_budget_on_owner_mail_first() {
    let p = page(&["owner question", &"digest".repeat(1000), "later"]);
    let out = decoded(&p);
    assert_eq!(out["messages"][0]["body"], "owner question");
    assert_eq!(out["messages"][0]["body_read"], serde_json::Value::Null);
    assert_eq!(out["messages"][0]["complete"], true);
    assert_eq!(out["messages"][1]["complete"], false);
    assert_eq!(out["messages"][2]["body"], "");
    let used: usize = out["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| terminal_json(&m["body"]).len() - 2)
        .sum();
    assert_eq!(used, INLINE_BODY_BYTES);
}

#[test]
fn utf8_and_escaped_control_boundaries_preserve_continuation_offsets() {
    for ending in [
        "é", "🦀", "\u{1b}", "\n", "\u{9b}", "\u{7f}", "\u{202e}", "\"", "\\",
    ] {
        for available in 0..=6 {
            let body = format!("{}{}", "a".repeat(INLINE_BODY_BYTES - available), ending);
            let p = page(&[&body]);
            let out = decoded(&p);
            let m = &out["messages"][0];
            let offset: usize = m["next_offset"].as_str().unwrap().parse().unwrap();
            assert!(body.is_char_boundary(offset));
            assert_eq!(m["body"].as_str().unwrap(), &body[..offset]);
            assert_eq!(m["complete"], offset == body.len());
            assert!(terminal_json(&m["body"]).len() - 2 <= INLINE_BODY_BYTES);
            if offset < body.len() {
                assert_eq!(m["body_read"]["offset"], offset.to_string());
                assert_eq!(m["body_read"]["message_id"], p.messages[0]["message_id"]);
            }
        }
    }
}

#[test]
fn attachments_ids_and_page_continuation_survive_terminal_escaping() {
    let mut p = page(&["text\n\u{1b}[201~\r\u{9b}\u{202e}'$(touch /tmp/untrusted)"]);
    let id = Uuid::new_v4();
    p.messages[0]["attachments"] = serde_json::json!([
        {"id": id, "name": "file\n\u{1b}name", "size_bytes": 7}
    ]);
    p.has_more = true;
    let out = decoded(&p);
    assert_eq!(out["messages"][0]["body"], p.messages[0]["body"]);
    assert_eq!(
        out["messages"][0]["attachments"],
        serde_json::json!([{ "id": id }])
    );
    assert_eq!(
        out["inbox_read"]["after"],
        ((9_u128 << 64) | 11).to_string()
    );
    assert_eq!(out["messages"][0]["complete"], true);
}

#[test]
fn short_owner_mail_eliminates_body_read_round_trips() {
    let start = std::time::Instant::now();
    let samples = 1000;
    let mut body_reads = 0;
    for _ in 0..samples {
        let mut p = page(&["Please report project status."]);
        let line = prepare_input(Uuid::nil(), &mut p, &Delivery::default()).unwrap();
        assert!(line.len() <= 4096);
        let out: serde_json::Value =
            serde_json::from_str(line.strip_prefix(INLINE_PREFIX).unwrap()).unwrap();
        body_reads += usize::from(!out["messages"][0]["body_read"].is_null());
        assert!(out["inbox_read"].is_null());
    }
    assert_eq!(body_reads, 0);
    eprintln!(
        "inline benchmark: {samples} short owner messages; body reads {samples} -> {body_reads}; render+decode {:?}",
        start.elapsed()
    );
}

#[test]
fn terminal_bound_keeps_unrepresented_mail_queued_and_cursors_independent() {
    let bodies = vec!["large body 🦀"; 32];
    let mut p = page(&bodies);
    let delivery = Delivery {
        delivered_cursor: 0,
        inbox_cursor: 0,
        ..Default::default()
    };
    let line = prepare_input(Uuid::nil(), &mut p, &delivery).unwrap();
    assert!(line.len() <= 4096);
    assert!(p.has_more);
    assert!(p.messages.len() < 32);
    assert_eq!(p.owner_cursor, 1);
    assert_eq!(p.inbox_cursor, p.messages.len() as i64);
    let out: serde_json::Value =
        serde_json::from_str(line.strip_prefix(INLINE_PREFIX).unwrap()).unwrap();
    assert_eq!(out["messages"][0]["body"], "large body 🦀");
    assert_eq!(
        out["inbox_read"]["after"],
        ((1_u128 << 64) | p.inbox_cursor as u128).to_string()
    );
}

#[test]
fn oversized_body_fits_terminal_with_attachment_and_byte_continuation() {
    let body = "é🦀\n\u{1b}".repeat(4096);
    let mut p = page(&[&body]);
    p.messages[0]["attachments"] = serde_json::json!([{ "id": Uuid::new_v4() }]);
    let line = prepare_input(Uuid::nil(), &mut p, &Delivery::default()).unwrap();
    assert!(line.len() <= 4096);
    assert!(line.chars().all(|c| !c.is_control()));
    let out: serde_json::Value =
        serde_json::from_str(line.strip_prefix(INLINE_PREFIX).unwrap()).unwrap();
    let m = &out["messages"][0];
    let offset: usize = m["next_offset"].as_str().unwrap().parse().unwrap();
    assert!(offset > 0 && offset < body.len());
    assert_eq!(m["body"], body[..offset]);
    assert_eq!(m["body_read"]["offset"], offset.to_string());
    assert_eq!(m["attachments"], p.messages[0]["attachments"]);
    assert_eq!(m["complete"], false);
}

#[test]
fn held_task_wake_carries_current_facts_and_respects_the_context_setting() {
    let task = Uuid::from_u128(1);
    let work = json!({"task_id":task,"task_state":"active","version":"9",
        "readiness":{"state":"held","reasons":[{"code":"task_held",
            "hold_reason":"harness_silence","wake_condition":"owner_retry_authorized"}]}});
    let latest = json!({"attempt_id":Uuid::from_u128(2),"attempt_state":"finished",
        "result_id":Uuid::from_u128(3),"result_state":"held","delivery_state":"held"});
    let context = task_context::project_work(Uuid::from_u128(4), &work, latest.clone());
    let mut p = page(&[&format!("Held task {task}")]);
    let mut remaining = SupervisorLimits::default().wake_task_context_max_bytes as usize;
    task_context::add_context(&mut p, 0, context.clone(), &mut remaining);
    let line = prepare_input(Uuid::nil(), &mut p, &Delivery::default()).unwrap();
    assert!(line.len() <= INLINE_BODY_BYTES);
    let out: Value = serde_json::from_str(line.strip_prefix(INLINE_PREFIX).unwrap()).unwrap();
    let shown = &out["messages"][0]["task_context"][0];
    assert_eq!(shown["task_state"], "active");
    assert_eq!(shown["version"], "9");
    assert_eq!(shown["holds"][0]["hold_reason"], "harness_silence");
    assert_eq!(
        shown["holds"][0]["wake_condition"],
        "owner_retry_authorized"
    );
    assert_eq!(shown["latest"], latest);
    assert_eq!(out["messages"][0]["complete"], true);
    assert!(
        terminal_json(&out["messages"][0]["task_context"]).len()
            <= SupervisorLimits::default().wake_task_context_max_bytes as usize
    );
    let configured = SupervisorLimits {
        wake_task_context_max_bytes: 256,
        ..Default::default()
    };
    let mut small = page(&["held"]);
    let mut remaining = configured.wake_task_context_max_bytes as usize;
    task_context::add_context(&mut small, 0, context, &mut remaining);
    assert!(small.messages[0].get("task_context").is_none());
}

#[test]
fn task_context_shares_one_escaped_byte_budget_across_messages() {
    let mut p = page(&["owner", &"digest".repeat(1000), "later"]);
    let mut remaining = 1024;
    let context = json!({"task_id":Uuid::from_u128(1),"hold_reason":"é\u{202e}".repeat(20),
        "latest":{"attempt_state":"finished","result_id":null,"result_state":null}});
    for index in 0..3 {
        task_context::add_context(&mut p, index, context.clone(), &mut remaining);
    }
    let used: usize = p
        .messages
        .iter()
        .filter_map(|m| m.get("task_context"))
        .map(|context| terminal_json(context).len())
        .sum();
    assert_eq!(used, 1024 - remaining);
    assert!(used <= 1024);
    let line = prepare_input(Uuid::nil(), &mut p, &Delivery::default()).unwrap();
    assert!(line.len() <= INLINE_BODY_BYTES);
    assert!(line.chars().all(|c| !terminal_control(c)));
    let out: Value = serde_json::from_str(line.strip_prefix(INLINE_PREFIX).unwrap()).unwrap();
    assert_eq!(out["messages"][0]["body"], "owner");
    assert_eq!(
        out["messages"][0]["task_context"][0]["latest"]["result_id"],
        Value::Null
    );
}
