use super::*;

#[test]
fn recovery_prefers_an_input_journal_over_a_stale_checkpoint() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let mut delivery = Delivery::default();
    delivery.save(root.path(), None).unwrap();
    let id = Uuid::new_v4();
    delivery.delivered_cursor = 12;
    delivery.inbox_cursor = 8;
    delivery.outstanding.insert(id, 4);
    delivery.inputs.push(1000);
    delivery.last_input = Some(1000);
    delivery.save(root.path(), Some(id)).unwrap();
    let recovered = Delivery::read(root.path()).unwrap();
    assert_eq!(
        (recovered.delivered_cursor, recovered.inbox_cursor),
        (12, 8)
    );
    assert_eq!(recovered.outstanding[&id], 4);
    assert_eq!(recovered.inputs, [1000]);
    // Recovery itself never creates a paste record, for either possible side
    // of the crash (nothing pasted yet, or Enter already sent).
    assert!(!root.path().join("pastes").exists());
}

#[test]
fn only_distinct_stop_events_advance_idle_count_across_restarts() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let mut delivery = Delivery::default();
    delivery.observe("first".into());
    delivery.observe("first".into());
    delivery.save(root.path(), None).unwrap();
    let mut recovered = Delivery::read(root.path()).unwrap();
    recovered.observe("first".into());
    assert_eq!(recovered.idle_count, 1);
    recovered.observe("second".into());
    assert_eq!(recovered.idle_count, 2);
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
        cursor: 1,
        owner: true,
        sender: serde_json::json!({"kind":"owner"}),
        acknowledged: false,
    };
    let system = SessionMail {
        id: Uuid::new_v4(),
        cursor: 1,
        owner: false,
        sender: serde_json::json!({"kind":"untrusted\ntext"}),
        acknowledged: false,
    };
    assert_eq!(
        pointer(&[&owner]),
        format!(
            "Mail {} from owner. Read it: aq message body {}",
            owner.id, owner.id
        )
    );
    assert_eq!(
        pointer(&[&owner, &system]),
        "2 new messages (1 owner). Run aq message inbox."
    );
    assert!(!pointer(&[&system]).contains('\n'));
}
