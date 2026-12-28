use super::*;
fn cap_node(health: WorkerHealth, total: Option<u32>) -> NodeCapacity {
    node_capacity(
        NodeInput {
            slot_view: None,
            id: uuid::Uuid::nil(),
            name: "n",
            health,
            last_seen_ms: None,
            backend_kind: None,
            total,
            occupied: 0,
            ceiling: None,
            snapshot: None,
            storage: None,
            sandbox_admission: None,
        },
        1_000,
    )
    .unwrap()
}

#[test]
fn timestamp_formats_millis_utc() {
    let expected = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(1_794_000_000_123)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    assert_eq!(crate::timestamp(1_794_000_000_123).unwrap().0, expected);
    assert!(expected.ends_with(".123Z"));
}
#[test]
fn node_capacity_offline_unreported_lists_both_reasons() {
    let n = cap_node(WorkerHealth::Offline, Some(2));
    assert_eq!(
        n.eligibility.reasons,
        vec![
            IneligibleReason::WorkerOffline,
            IneligibleReason::CapabilityUnreported
        ]
    );
    assert_eq!(n.slots.idle, Some(2));
}
#[test]
fn a_deferring_node_is_ineligible_and_none_of_its_slots_is_idle() {
    let deferral = SandboxAdmission {
        code: "sandbox_disk_headroom_unavailable".into(),
        since: crate::timestamp(500).unwrap(),
        available_bytes: Some(24_905_654_272),
        required_bytes: Some(34_359_738_368),
    };
    let snapshot = Snapshot {
        target: None,
        material_delivery: None,
        observed_at_ms: Some(900),
        expires_at_ms: 2_000,
        credential_bindings: Vec::new(),
    };
    let input = |admission| NodeInput {
        slot_view: None,
        id: uuid::Uuid::nil(),
        name: "n",
        health: WorkerHealth::Online,
        last_seen_ms: None,
        backend_kind: None,
        total: Some(8),
        occupied: 0,
        ceiling: None,
        snapshot: Some(&snapshot),
        storage: None,
        sandbox_admission: admission,
    };
    let n = node_capacity(input(Some(deferral)), 1_000).unwrap();
    assert_eq!(n.eligibility.state, EligibilityState::Ineligible);
    assert_eq!(
        n.eligibility.reasons,
        [IneligibleReason::SandboxAdmissionDeferred]
    );
    assert_eq!((n.slots.total, n.slots.idle), (Some(8), Some(0)));
    let (summary, _) = slot_summary(&[n], 0, false, 1_000).unwrap();
    assert_eq!(
        (summary.total.value, summary.idle.value),
        (Some(8), Some(0))
    );
    let ready = node_capacity(input(None), 1_000).unwrap();
    assert_eq!(ready.eligibility.state, EligibilityState::Eligible);
    assert_eq!(ready.slots.idle, Some(8));
}
#[test]
fn slot_summary_unknown_when_an_online_node_has_no_total() {
    let nodes = [cap_node(WorkerHealth::Online, None)];
    let (s, reason) = slot_summary(&nodes, 0, false, 1_000).unwrap();
    assert!(matches!(
        (s.total.value, s.total.accuracy, s.idle.accuracy),
        (None, Accuracy::Unknown, Accuracy::Unknown)
    ));
    assert_eq!(
        reason.as_deref(),
        Some(
            "Some online workers advertise no slot total; Some online workers have no fresh current-boot slot availability report"
        )
    );
}
#[test]
fn provider_unknown_without_fresh_report() {
    let accounts = vec![AccountInput {
        provider: "p".into(),
        account_reference: "a".into(),
        enabled: true,
        profiles: Vec::new(),
    }];
    let out = provider_availability(accounts, &[], 1_000).unwrap();
    let [account] = out.as_slice() else {
        panic!("expected just the configured account");
    };
    assert_eq!(
        (account.state, account.reason, account.available_nodes),
        (
            AvailabilityState::Unknown,
            Some(AvailabilityReason::NoFreshNodeReport),
            0
        )
    );
}

#[test]
fn class_table_maps_model_families() {
    use IntelligenceClass::*;
    for (model, class) in [
        ("claude-sonnet-5-5", Standard),
        ("claude-opus-5-5", Deep),
        ("claude-haiku-4-5", Fast),
        ("gpt-5.1-codex-mini", Fast),
        ("gpt-5-mini", Fast),
        ("o4-mini", Fast),
        ("gemini-2.5-flash", Fast),
        ("gemini-2.5-pro", Standard),
        ("gpt-5-codex", Standard),
    ] {
        assert_eq!(intelligence_class(model), class, "{model}");
    }
}
#[test]
fn reason_notes_a_cut_candidate_list() {
    assert_eq!(reason(None, false), None);
    assert!(reason(None, true).unwrap().contains("128 most recent"));
}

#[test]
fn provider_counts_per_attempt_delivery_and_rejects_stale_or_mismatched_readiness() {
    use aq_selection::{DeliveryCapability, ExecutionTarget, ProvisioningReadiness};
    let artifact = |id: &str| aq_selection::ArtifactRef {
        id: aq_selection::Text::new(id).unwrap(),
        version: aq_selection::Text::new("1").unwrap(),
        digest: aq_selection::Digest::of(id.as_bytes()),
    };
    let profile = artifact("credential");
    let adapter = artifact("delivery");
    let target = ExecutionTarget::Worker {
        node_id: uuid::Uuid::nil(),
        boot_id: uuid::Uuid::from_u128(1),
    };
    let mut snapshot = Snapshot {
        target: Some(target.clone()),
        material_delivery: Some(DeliveryCapability {
            adapter: adapter.clone(),
            version: 1,
        }),
        observed_at_ms: Some(900),
        expires_at_ms: 2_000,
        credential_bindings: vec![Binding {
            credential_profile: profile.clone(),
            credential_revision: 1,
            available: false,
            observed_at_ms: 900,
            expires_at_ms: 2_000,
            preparation: Some(ProvisioningReadiness {
                owner: artifact("owner"),
                credential_profile: profile.clone(),
                credential_revision: 1,
                target,
                delivery: DeliveryCapability {
                    adapter,
                    version: 1,
                },
                observed_at_ms: 900,
                expires_at_ms: 1_500,
            }),
        }],
    };
    let availability = |s: &Snapshot, now| {
        provider_availability(
            vec![AccountInput {
                provider: "openai".into(),
                account_reference: "subscription".into(),
                enabled: true,
                profiles: vec![profile.clone()],
            }],
            &live(std::iter::once(s), Some, now),
            now,
        )
        .unwrap()
        .remove(0)
    };
    assert_eq!(availability(&snapshot, 1_000).available_nodes, 1);
    assert_eq!(
        availability(&snapshot, 1_000).state,
        AvailabilityState::Available
    );
    assert_eq!(
        availability(&snapshot, 1_000).fresh_until.unwrap().0,
        crate::timestamp(1_500).unwrap().0
    );
    snapshot.credential_bindings.push(Binding {
        credential_profile: profile.clone(),
        credential_revision: 1,
        preparation: None,
        available: true,
        observed_at_ms: 900,
        expires_at_ms: 2_000,
    });
    assert_eq!(
        availability(&snapshot, 1_000).available_nodes,
        1,
        "multiple bindings still count as one node"
    );
    snapshot.credential_bindings.pop();
    assert_eq!(availability(&snapshot, 1_500).available_nodes, 0);
    snapshot.credential_bindings[0]
        .preparation
        .as_mut()
        .unwrap()
        .credential_revision = 2;
    assert_eq!(availability(&snapshot, 1_000).available_nodes, 0);
    snapshot.credential_bindings[0]
        .preparation
        .as_mut()
        .unwrap()
        .credential_revision = 1;
    snapshot.material_delivery.as_mut().unwrap().adapter = artifact("other-adapter");
    assert_eq!(availability(&snapshot, 1_000).available_nodes, 0);
    snapshot.credential_bindings[0].available = true;
    assert_eq!(availability(&snapshot, 1_000).available_nodes, 1);
    assert_eq!(
        availability(&snapshot, 2_000).state,
        AvailabilityState::Unknown
    );
}

#[test]
fn recovery_capacity_and_summary_match_journal_union() {
    let node = uuid::Uuid::from_u128(1);
    let boot = uuid::Uuid::from_u128(2);
    let report = SlotAvailabilityReport {
        recovery_incidents: Vec::new(),
        node_id: node,
        boot_id: boot,
        observed_at_ms: 1_000,
        unavailable: (1..=7)
            .map(|slot| UnavailableSlot {
                slot,
                code: "local_recovery".into(),
                since_ms: 500,
                identity: None,
            })
            .collect(),
    };
    let slots = aq_machine_control::slots::assemble(
        12,
        vec![1, 2],
        false,
        aq_machine_control::slot_availability::observation(
            node,
            Some(boot),
            Some(report),
            1_000,
            2_000,
        ),
    );
    let n = node_capacity(
        NodeInput {
            slot_view: Some(&slots),
            id: node,
            name: "worker",
            health: WorkerHealth::Online,
            last_seen_ms: None,
            backend_kind: None,
            total: Some(12),
            occupied: 2,
            ceiling: None,
            snapshot: None,
            storage: None,
            sandbox_admission: None,
        },
        2_000,
    )
    .unwrap();
    assert_eq!(
        (n.slots.total, n.slots.occupied, n.slots.idle),
        (Some(12), 7, Some(5))
    );
    let (summary, reason) = slot_summary(&[n], 7, false, 2_000).unwrap();
    assert_eq!(
        (
            summary.total.value,
            summary.occupied.value,
            summary.idle.value
        ),
        (Some(12), Some(7), Some(5))
    );
    assert!(reason.is_none());
    let n = cap_node(WorkerHealth::Online, Some(12));
    let (summary, reason) = slot_summary(&[n], 0, false, 2_000).unwrap();
    assert!(matches!(summary.idle.accuracy, Accuracy::Unknown));
    assert!(matches!(summary.coverage.state, Completeness::Partial));
    assert!(reason.unwrap().contains("slot availability"));
}
