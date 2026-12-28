use super::*;
#[test]
fn machine_fixtures_round_trip_and_validate() {
    for text in [LINUX, WINDOWS] {
        let report: MachineReport = serde_json::from_str(text).unwrap();
        assert_eq!(report.validate(), Ok(()));
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::from_str::<serde_json::Value>(text).unwrap()
        );
    }
}
/// A worker from aq-worker 563c68aa on adds `disk_capacity`; the server refused the whole
/// report for it, and with it the node's load and slots.
#[test]
fn disk_capacity_is_optional_and_kept() {
    let without: serde_json::Value = serde_json::from_str(LINUX).unwrap();
    assert!(without.get("disk_capacity").is_none());
    let usage = serde_json::json!({"slot_workspaces": 11, "slot_archives": 12, "kept_refs_objects": 13,
        "harness_bundles": 14, "sandbox_images_caches": 15, "logs": 16});
    let mut unmeasured = usage.clone();
    unmeasured["kept_refs_objects"] = serde_json::Value::Null;
    unmeasured["sandbox_images_caches"] = serde_json::Value::Null;
    // As the worker serializes them: a floor or measurement it does not know is null.
    for capacity in [
        serde_json::json!({"free_bytes": 99, "launch_floor_bytes": 100, "reclaim_margin_bytes": 10,
            "disk_below_floor": true, "usage": usage}),
        serde_json::json!({"free_bytes": 99, "launch_floor_bytes": null, "reclaim_margin_bytes": 10,
            "disk_below_floor": false, "usage": unmeasured}),
    ] {
        let mut sent = without.clone();
        sent["disk_capacity"] = capacity;
        let report: MachineReport = serde_json::from_value(sent.clone()).unwrap();
        assert_eq!(report.validate(), Ok(()));
        assert_eq!(serde_json::to_value(&report).unwrap(), sent);
    }
}
#[test]
fn machine_validate_rejects_each_rule() {
    let base: MachineReport = serde_json::from_str(LINUX).unwrap();
    let case = |edit: &dyn Fn(&mut MachineReport)| {
        let mut r = base.clone();
        edit(&mut r);
        r.validate()
    };
    type Edit = fn(&mut MachineReport);
    let invalid: &[(Edit, &str)] = &[
        (|r| r.schema_version = 2, "schema_version"),
        (|r| r.machine.key = Some(String::new()), "key"),
        (|r| r.machine.key = Some("Upper".into()), "key"),
        (|r| r.machine.key = Some("-lead".into()), "key"),
        (|r| r.machine.key = Some("a".repeat(64)), "key"),
        (|r| r.machine.label = Some(String::new()), "label"),
        (|r| r.machine.label = Some("a\nb".into()), "label"),
        (|r| r.machine.label = Some("a".repeat(65)), "label"),
        (|r| r.logical_cpus = 0, "logical_cpus"),
        (|r| r.logical_cpus = 4097, "logical_cpus"),
        (|r| r.memory_total_bytes = 0, "memory"),
        (|r| r.memory_used_bytes = r.memory_total_bytes + 1, "memory"),
        (|r| r.cpu_busy_bps = 10_001, "cpu_busy_bps"),
        (|r| r.disk_free_bytes = None, "disk"),
        (
            |r| r.disk_free_bytes = Some(r.disk_total_bytes.unwrap() + 1),
            "disk",
        ),
        (
            |r| r.sandbox_admission.as_mut().unwrap().code = "Disk full".into(),
            "sandbox_admission",
        ),
        (
            |r| r.sandbox_admission.as_mut().unwrap().required_bytes = None,
            "sandbox_admission",
        ),
        (
            |r| r.sandbox_admission.as_mut().unwrap().since_ms = r.observed_at_ms + 1,
            "sandbox_admission",
        ),
    ];
    for &(edit, field) in invalid {
        assert_eq!(case(&edit), Err(field));
    }
}
#[test]
fn memory_used_bps_rounds_down() {
    let mut r: MachineReport = serde_json::from_str(LINUX).unwrap();
    r.memory_total_bytes = 3;
    r.memory_used_bytes = 1;
    assert_eq!(r.memory_used_bps(), 3333);
}
#[test]
fn worker_machine_schema_matches_protocol() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/worker-machine/v1/schema.json"
    );
    let want = serde_json::to_string_pretty(&schemars::schema_for!(MachineReport)).unwrap() + "\n";
    if std::env::var_os("AQ_WRITE_PROTOCOL").is_some() {
        std::fs::write(path, &want).unwrap();
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), want);
}

#[test]
fn slot_availability_is_optional_validated_and_round_trips() {
    let mut r: MachineReport = serde_json::from_str(LINUX).unwrap();
    assert!(r.slot_availability.is_none());
    let report = SlotAvailabilityReport {
        recovery_incidents: Vec::new(),
        node_id: Uuid::from_u128(1),
        boot_id: Uuid::from_u128(2),
        observed_at_ms: r.observed_at_ms,
        unavailable: vec![UnavailableSlot {
            slot: 7,
            code: "local_recovery".into(),
            since_ms: r.observed_at_ms - 100,
            identity: None,
        }],
    };
    r.slot_availability = Some(report.clone());
    assert_eq!(r.validate(), Ok(()));
    assert_eq!(
        serde_json::from_value::<MachineReport>(serde_json::to_value(&r).unwrap()).unwrap(),
        r
    );
    for bad in [
        SlotAvailabilityReport {
            observed_at_ms: r.observed_at_ms + 1,
            ..report.clone()
        },
        SlotAvailabilityReport {
            recovery_incidents: Vec::new(),
            node_id: Uuid::nil(),
            ..report.clone()
        },
        SlotAvailabilityReport {
            unavailable: vec![UnavailableSlot {
                slot: 0,
                ..report.unavailable[0].clone()
            }],
            ..report.clone()
        },
        SlotAvailabilityReport {
            unavailable: vec![UnavailableSlot {
                code: "bad reason".into(),
                ..report.unavailable[0].clone()
            }],
            ..report.clone()
        },
        SlotAvailabilityReport {
            unavailable: vec![UnavailableSlot {
                since_ms: r.observed_at_ms + 1,
                ..report.unavailable[0].clone()
            }],
            ..report.clone()
        },
    ] {
        r.slot_availability = Some(bad);
        assert_eq!(r.validate(), Err("slot_availability"));
    }
    r.slot_availability = Some(SlotAvailabilityReport {
        unavailable: vec![],
        ..report
    });
    assert_eq!(r.validate(), Ok(()));
}

#[test]
fn held_slot_identity_round_trips_known_unknown_and_legacy() {
    let mut machine: serde_json::Value = serde_json::from_str(LINUX).unwrap();
    let observed = machine["observed_at_ms"].as_u64().unwrap();
    machine["slot_availability"] = serde_json::json!({
        "node_id":Uuid::from_u128(1), "boot_id":Uuid::from_u128(2),
        "observed_at_ms": observed, "unavailable": [
            {"slot":1,"code":"local_recovery","since_ms":observed,
             "identity":{"status":"known","attempt_id":Uuid::from_u128(3),
                         "assignment_generation":4,"boot_id":Uuid::from_u128(5)}},
            {"slot":2,"code":"local_recovery","since_ms":observed,
             "identity":{"status":"unknown","missing_evidence":"journal_missing"}},
            {"slot":4,"code":"local_recovery","since_ms":observed}
        ]
    });
    let decoded: MachineReport = serde_json::from_value(machine.clone()).unwrap();
    assert_eq!(decoded.validate(), Ok(()));
    assert_eq!(serde_json::to_value(decoded).unwrap(), machine);
    for (field, invalid) in [
        ("attempt_id", serde_json::json!(Uuid::nil())),
        ("boot_id", serde_json::json!(Uuid::nil())),
        ("assignment_generation", serde_json::json!(0)),
    ] {
        let mut bad = machine.clone();
        bad["slot_availability"]["unavailable"][0]["identity"][field] = invalid;
        let report: MachineReport = serde_json::from_value(bad).unwrap();
        assert_eq!(report.validate(), Err("slot_availability"));
    }
    for identity in [
        serde_json::json!({"status":"known","attempt_id":Uuid::from_u128(3)}),
        serde_json::json!({"status":"unknown","missing_evidence":"journal_missing","attempt_id":Uuid::from_u128(3)}),
        serde_json::json!({"status":"future"}),
        serde_json::json!({"status":"unknown","missing_evidence":"private local detail"}),
    ] {
        let mut bad = machine.clone();
        bad["slot_availability"]["unavailable"][0]["identity"] = identity;
        assert!(serde_json::from_value::<MachineReport>(bad).is_err());
    }
}

#[test]
fn held_slot_unknown_codes_match_the_worker_contract() {
    let contract = include_str!("../../../../docs/operations/held-slot-identity.md");
    let list = contract
        .split("`missing_evidence` is a fixed, nonempty code: ")
        .nth(1)
        .unwrap()
        .split('.')
        .next()
        .unwrap();
    let codes: Vec<_> = list
        .replace(", or ", ", ")
        .split(", ")
        .map(|code| code.split_whitespace().next().unwrap().to_owned())
        .collect();
    assert_eq!(codes.len(), 16);
    for code in codes {
        let raw = serde_json::json!({"status":"unknown","missing_evidence":code});
        let identity: aq_dashboard_contract::HeldSlotIdentity =
            serde_json::from_value(raw.clone()).unwrap();
        assert!(identity.validate());
        assert_eq!(serde_json::to_value(identity).unwrap(), raw);
    }
}
