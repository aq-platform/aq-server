use super::*;
use crate::{Effects, hot::LaunchOwner as HotOwner};
use serde_json::Value;

const FIXTURES: &str = include_str!("../../../protocol/terminal-retention/v1/fixtures.json");

fn fixtures() -> Value {
    serde_json::from_str(FIXTURES).unwrap()
}
fn request(name: &str) -> Request {
    serde_json::from_value(fixtures()[name].clone()).unwrap()
}
fn hot(request: &Request) -> HotState {
    HotState {
        schema_version: 1,
        status: Status::Finished,
        grant: Some(aq_session_protocol::ProfiledGrant {
            binding: request.binding.clone(),
            grant_id: request.grant_id,
            expires_at_ms: 1,
        }),
        execution_deadline_ms: Some(2),
        owner: Some(HotOwner {
            guardian_id: request.owner.guardian_id,
            launch_id: request.owner.launch_id,
            reservation_id: request.owner.reservation_id,
        }),
        preparation_operation_id: None,
        cancellation_id: None,
        revoked: false,
        stop: Stop::Stopped {
            receipt: request.stopped_receipt.clone(),
        },
        retention: Retention::Unknown,
        effects: Effects::Unknown,
    }
}
fn export(request: &Request) -> Export {
    let RetentionIdentity::SourceExport {
        artifact_id,
        manifest_digest,
        checkpoint,
    } = &request.retention
    else {
        panic!("source export fixture")
    };
    let confirmed: Reply = serde_json::from_value(fixtures()["confirmed"].clone()).unwrap();
    let Reply::Confirmed { receipt } = confirmed else {
        panic!("confirmed fixture")
    };
    Export {
        artifact_id: *artifact_id,
        manifest_digest: manifest_digest.as_str().into(),
        checkpoint: checkpoint.clone(),
        reference: receipt.retention,
    }
}
fn node(request: &Request) -> Uuid {
    match request.binding.session {
        aq_admission::SessionIdentity::Remote { node_id, .. } => node_id,
        _ => panic!("remote fixture"),
    }
}
fn decide_with(
    request: &Request,
    hot: &HotState,
    stop: Option<&str>,
    export: Option<&Export>,
) -> Result<ArtifactRef, RefusalCode> {
    // Every fixture shares the recorded binding of the `request` fixture.
    let binding = self::request("request").binding;
    let recorded = Recorded {
        node_id: node(request),
        binding: &binding,
        hot,
        stop_receipt_digest: stop,
        export,
    };
    decide(request, node(request), Some(&recorded))
}

#[test]
fn every_fixture_decodes_and_reencodes_exactly() {
    let all = fixtures();
    for (name, value) in all.as_object().unwrap() {
        let again = if name.starts_with("request") {
            let r: Request = serde_json::from_value(value.clone()).unwrap();
            r.validate().unwrap();
            serde_json::to_value(r).unwrap()
        } else {
            serde_json::to_value(serde_json::from_value::<Reply>(value.clone()).unwrap()).unwrap()
        };
        assert_eq!(&again, value, "{name}");
        assert!(
            serde_json::to_vec(value).unwrap().len() <= MAX_BYTES,
            "{name}"
        );
    }
}

#[test]
fn the_confirmed_fixture_is_the_request_it_answers() {
    let request = request("request");
    let Reply::Confirmed { receipt } =
        serde_json::from_value(fixtures()["confirmed"].clone()).unwrap()
    else {
        panic!("confirmed fixture")
    };
    assert_eq!(receipt.request_digest, request.digest().unwrap());
    assert_eq!(receipt.operation_id, request.operation_id);
    assert_eq!(receipt.attempt_id, request.binding.attempt_id);
    assert_eq!(receipt.owner, request.owner);
    assert_eq!(receipt.stopped_receipt, request.stopped_receipt);
    assert_eq!(receipt.retention_identity, request.retention);
    assert_eq!(receipt.node_id, node(&request));
}

#[test]
fn every_refusal_fixture_carries_its_codes_action() {
    for (name, value) in fixtures().as_object().unwrap() {
        if let Ok(Reply::Refused { refusal }) = serde_json::from_value::<Reply>(value.clone()) {
            assert_eq!(refusal.action, refusal.code.action(), "{name}");
            assert!(refusal.action.len() <= 128, "{name}");
        }
    }
}

#[test]
fn the_admitted_input_export_of_a_recorded_stop_is_confirmed() {
    let request = request("request");
    let (hot, export) = (hot(&request), export(&request));
    let digest = request.stopped_receipt.digest.as_str();
    let confirmed = decide_with(&request, &hot, Some(digest), Some(&export)).unwrap();
    assert_eq!(confirmed, export.reference);
    // An identical retry against the unchanged record gets the same answer.
    assert_eq!(
        decide_with(&request, &hot, Some(digest), Some(&export)),
        Ok(confirmed)
    );
}

#[test]
fn a_retained_receipt_is_confirmed_only_when_the_server_holds_exactly_it() {
    let request = request("request_retained");
    let RetentionIdentity::Retained { receipt } = &request.retention else {
        panic!("retained fixture")
    };
    let digest = request.stopped_receipt.digest.as_str();
    let mut hot = hot(&request);
    let unknown = decide_with(&request, &hot, Some(digest), None);
    assert_eq!(unknown, Err(RefusalCode::RetentionUnknown));
    hot.retention = Retention::Retained {
        receipt: receipt.clone(),
    };
    assert_eq!(
        decide_with(&request, &hot, Some(digest), None),
        Ok(receipt.clone())
    );
    let mut other = receipt.clone();
    other.digest = Digest::of(b"another retention");
    hot.retention = Retention::Retained { receipt: other };
    assert_eq!(
        decide_with(&request, &hot, Some(digest), None),
        Err(RefusalCode::RetentionIdentityMismatch)
    );
}

#[test]
fn unknown_mismatched_and_quarantined_identities_are_refused() {
    let request = request("request");
    let (hot, export) = (hot(&request), export(&request));
    let digest = request.stopped_receipt.digest.as_str();
    let run = |r: &Request, h: &HotState, stop: Option<&str>| {
        decide_with(r, h, stop, Some(&export)).unwrap_err()
    };
    // Another node's attempt is indistinguishable from none.
    assert_eq!(
        decide(&request, Uuid::from_u128(9), None),
        Err(RefusalCode::UnknownAttempt)
    );
    let binding = request.binding.clone();
    let recorded = Recorded {
        node_id: node(&request),
        binding: &binding,
        hot: &hot,
        stop_receipt_digest: Some(digest),
        export: Some(&export),
    };
    assert_eq!(
        decide(&request, Uuid::from_u128(9), Some(&recorded)),
        Err(RefusalCode::UnknownAttempt)
    );
    let mut changed = request.clone();
    changed.binding.offer_id = Uuid::from_u128(8);
    assert_eq!(
        run(&changed, &hot, Some(digest)),
        RefusalCode::BindingMismatch
    );
    let mut changed = request.clone();
    changed.owner.launch_id = Uuid::from_u128(8);
    assert_eq!(
        run(&changed, &hot, Some(digest)),
        RefusalCode::OwnerMismatch
    );
    let mut changed = request.clone();
    changed.grant_id = Uuid::from_u128(8);
    assert_eq!(
        run(&changed, &hot, Some(digest)),
        RefusalCode::OwnerMismatch
    );
    let quarantined = self::request("request_quarantined");
    assert_eq!(
        run(&quarantined, &hot, Some(digest)),
        RefusalCode::RetentionQuarantined
    );
    let mismatch = self::request("request_mismatch");
    assert_eq!(
        run(&mismatch, &hot, Some(digest)),
        RefusalCode::RetentionIdentityMismatch
    );
    assert_eq!(
        decide_with(&request, &hot, Some(digest), None),
        Err(RefusalCode::RetentionUnknown)
    );
    let mut changed = request.clone();
    changed.stopped_receipt.digest = Digest::of(b"another stop");
    assert_eq!(
        run(&changed, &hot, Some(digest)),
        RefusalCode::StoppedReceiptMismatch
    );
}

#[test]
fn only_a_finished_attempt_with_its_recorded_stop_receipt_is_stopped() {
    let request = request("request");
    let export = export(&request);
    let digest = request.stopped_receipt.digest.as_str();
    let mut running = hot(&request);
    running.stop = Stop::Running;
    running.status = Status::Granted;
    let stop = |h: &HotState, d: Option<&str>| decide_with(&request, h, d, Some(&export));
    assert_eq!(
        stop(&running, Some(digest)),
        Err(RefusalCode::StopNotRecorded)
    );
    // A hot projection without the stop receipt bytes (for example a lost-attempt release).
    assert_eq!(
        stop(&hot(&request), None),
        Err(RefusalCode::StopNotRecorded)
    );
    let other = Digest::of(b"other bytes");
    assert_eq!(
        stop(&hot(&request), Some(other.as_str())),
        Err(RefusalCode::StopNotRecorded)
    );
}

#[test]
fn a_recorded_confirmation_replays_only_for_the_same_request() {
    let request = request("request");
    let Reply::Confirmed { receipt } =
        serde_json::from_value(fixtures()["confirmed"].clone()).unwrap()
    else {
        panic!("confirmed fixture")
    };
    let digest = request.digest().unwrap();
    let attempt = request.binding.attempt_id;
    let receipt = *receipt;
    let stored = [receipt.clone()];
    assert_eq!(replay(&digest, attempt, &stored), Ok(receipt.clone()));
    let other = Digest::of(b"changed request");
    assert_eq!(
        replay(&other, attempt, &stored),
        Err(RefusalCode::OperationConflict)
    );
    assert_eq!(
        replay(&digest, Uuid::from_u128(7), &stored),
        Err(RefusalCode::OperationConflict)
    );
    let two = [receipt.clone(), receipt];
    assert_eq!(
        replay(&digest, attempt, &two),
        Err(RefusalCode::OperationConflict)
    );
}

#[test]
fn malformed_requests_are_rejected_before_any_lookup() {
    let request = request("request");
    let mut bad = request.clone();
    bad.schema_version = 2;
    assert!(bad.validate().is_err());
    let mut bad = request.clone();
    bad.operation_id = Uuid::nil();
    assert!(bad.validate().is_err());
    let mut bad = request.clone();
    bad.retention = RetentionIdentity::QuarantinedSandbox {
        checkpoint: "HEAD".into(),
    };
    assert!(bad.validate().is_err());
    let mut value = serde_json::to_value(&request).unwrap();
    value["extra"] = Value::Bool(true);
    assert!(serde_json::from_value::<Request>(value).is_err());
}
