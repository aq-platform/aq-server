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

#[test]
fn pointers_name_mail_without_pasting_its_body_or_sender_text() {
    let owner = SessionMail {
        id: Uuid::new_v4(),
        cursor: 9,
        owner: true,
        sender: serde_json::json!({"kind":"owner"}),
        acknowledged: false,
    };
    let system = SessionMail {
        id: Uuid::new_v4(),
        cursor: 11,
        owner: false,
        sender: serde_json::json!({"kind":"untrusted\ntext"}),
        acknowledged: false,
    };
    let conversation = Uuid::new_v4();
    let delivery = Delivery {
        delivered_cursor: 4,
        inbox_cursor: 7,
        ..Default::default()
    };
    let recipient = serde_json::json!({"kind":"global_supervisor","conversation_id":conversation});
    // The real container's entry point, spelled out rather than shared.
    let run = |name: &str, params: serde_json::Value| {
        format!(
            "echo '{}' | /usr/local/bin/aq-supervisor-host tool {name}",
            serde_json::json!({ "params": params })
        )
    };
    assert_eq!(
        pointer(conversation, &[&owner], &delivery),
        format!(
            "Mail {} from owner. Read it: {}",
            owner.id,
            run(
                "message.body",
                serde_json::json!({"recipient":recipient,"message_id":owner.id,"offset":"0","max_bytes":16384})
            )
        )
    );
    // Gaps do not change the delivered cursor pair advertised by a notice.
    let after = ((4_u128 << 64) | 7).to_string();
    assert_eq!(
        pointer(conversation, &[&owner, &system], &delivery),
        format!(
            "2 new messages (1 owner). Run: {}",
            run(
                "message.inbox",
                serde_json::json!({"recipient":recipient,"after":after,"limit":32,"unread_only":true})
            )
        )
    );
    assert!(!pointer(conversation, &[&system], &delivery).contains('\n'));
}
