use super::super::*;

pub(super) fn assert_refused<T: std::fmt::Debug>(result: Result<T>, expected: ErrorCode) {
    match result {
        Err(Error::Refused(code, _)) => assert_eq!(code, expected),
        other => panic!("expected {expected:?}, got {other:?}"),
    }
}

pub(super) fn granted_attempt() -> AttemptState {
    let identity = NodeIdentity {
        node_id: Uuid::new_v4(),
        boot_id: Uuid::new_v4(),
    };
    let attempt = AttemptRef {
        attempt_id: Uuid::new_v4(),
        session_id: Uuid::new_v4(),
        generation: 1,
    };
    let spec = ExecutionSpec {
        project_id: Uuid::new_v4(),
        harness: FAKE_HARNESS_CAPABILITY.into(),
        resolved_spec_digest: String::new(),
        fixture_output: "finished".into(),
        resources: Resources {
            slots: 1,
            cpu_millis: 100,
            memory_bytes: 1024,
            disk_bytes: 1024,
        },
        required_capabilities: vec![FAKE_HARNESS_CAPABILITY.into()],
        bindings: None,
    }
    .seal();
    let offer = Offer {
        offer_id: Uuid::new_v4(),
        identity: identity.clone(),
        attempt: attempt.clone(),
        spec,
        offer_expires_at_ms: 1000,
        reservation_ttl_ms: 1000,
    };
    let grant = Grant {
        identity,
        attempt,
        offer_id: offer.offer_id,
        reservation_id: Uuid::new_v4(),
        resolved_spec_digest: offer.spec.resolved_spec_digest.clone(),
        grant_sequence: 1,
        valid_for_ms: 100,
        reservation_deadline_ms: 1000,
    };
    AttemptState {
        task_id: Uuid::new_v4(),
        offer,
        status: AuthorityStatus::Granted,
        grant: Some(grant),
        grant_expires_at_ms: 100,
        last_observation: None,
        report: None,
        disposition: None,
        cancellation_id: None,
        cancellation_reason: None,
        stopped: false,
        may_have_started: false,
    }
}
