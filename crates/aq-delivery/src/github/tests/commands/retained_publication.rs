use super::*;
use crate::retained_publication::Identity;

fn identity() -> Identity {
    Identity {
        project_id: Uuid::from_u128(1),
        repository_id: target().git.repository_id,
        binding_generation: target().git.binding_generation,
        task_id: TASK,
        attempt_id: Uuid::from_u128(2),
        report_id: Uuid::from_u128(3),
        revision: "c".repeat(64),
        head: sha('a'),
        checkpoint: None,
        pin_candidate: None,
    }
}
fn request(id: &Identity) -> Value {
    json!({"project":id.project_id,"task":id.task_id,"result_head":id.head,
        "publication_target":target(),"result_ready":{"project_id":id.project_id,"task_id":id.task_id,
        "attempt_id":id.attempt_id,"result_id":id.report_id}})
}

#[tokio::test]
async fn a_retained_checkpoint_publishes_its_exact_candidate_under_the_forge_lease() {
    use crate::retained_publication::RetainedCheckpoint;

    let mut id = identity();
    let handle = Uuid::new_v4();
    id.checkpoint = Some(RetainedCheckpoint {
        receipt_id: Uuid::new_v4(),
        retention_handle: handle,
    });
    let candidate = id.candidate().unwrap();
    let candidate_id = candidate.id;
    let operation = Uuid::new_v4();
    let oid = json!({"algorithm":"sha1","hex":id.head});
    let lease = sha('b');
    let expected = json!({"candidate_id":candidate_id,"target":task_branch(TASK),
        "expected_old":{"algorithm":"sha1","hex":lease},"update":"replace"});
    let bad = Arc::new(Mutex::new(false));
    let changed = bad.clone();
    let git = FakeGit::start(move |r| match r["operation"].as_str().unwrap() {
        "candidate.create" => {
            assert_eq!(r["operation_id"], json!(candidate_id));
            assert_eq!(r["params"]["base"], oid);
            assert_eq!(
                r["params"]["sources"],
                json!([{"oid":oid,"retention_handle":handle}])
            );
            let head = if *changed.lock().unwrap() {
                json!({"algorithm":"sha1","hex":sha('c')})
            } else {
                oid.clone()
            };
            json!({"candidate_id":candidate_id,"retention_handle":candidate_id,
                "state":"ready","candidate":head,"clean_prefix":head})
        }
        "publish" => {
            assert_eq!(r["params"], expected);
            json!({"outcome":"applied","target":task_branch(TASK),"old":expected["expected_old"],"new":oid,
                "acknowledged_at":"2026-12-07T00:00:00Z"})
        }
        "operation.show" => {
            if r["params"]["target_operation_id"] != json!(operation) {
                return json!({"error":{"code":"operation_not_found","message":"unknown operation"}});
            }
            let mut params = expected.clone();
            if *changed.lock().unwrap() {
                params["candidate_id"] = json!(Uuid::new_v4());
            }
            let payload = json!({"operation":"publish","repository_id":target().git.repository_id,
                "expected_binding_generation":target().git.binding_generation,"params":params});
            json!({"version":1,"id":operation,"generation":1,"status":"complete",
                "payload_hash":crate::digest(&payload).unwrap(),"payload":payload,
                "result":{"outcome":"applied","target":task_branch(TASK),"old":expected["expected_old"],
                    "new":oid,"acknowledged_at":"2026-12-07T00:00:00Z"}})
        }
        "capabilities" => json!({}),
        other => panic!("unexpected operation {other}"),
    });
    let (delivery, mock) = delivery(&git).await;
    let target = target();
    id.prepare_source(&delivery, &target).await.unwrap();
    let branch = || TaskOperation::new(operation, &target, TASK);
    let step = done(
        delivery
            .branch_publish_from(branch(), Some(&lease), Some(&id.head), Some(candidate))
            .await,
    );
    assert_eq!(
        (step.outcome, step.output),
        ("published", json!({"head":id.head}))
    );
    let read =
        || delivery.inspect_publication_from(branch(), Some(&lease), &id.head, Some(candidate));
    let journal = read().await;
    assert_eq!(journal["published"], true);
    assert_eq!(journal["receipt"]["new"]["hex"], id.head);
    let missing = Uuid::new_v4();
    let absent = delivery
        .inspect_publication_from(
            TaskOperation::new(missing, &target, TASK),
            Some(&lease),
            &id.head,
            Some(candidate),
        )
        .await;
    assert_eq!(absent["state"], "absent");
    assert_eq!(absent["operation_id"], json!(missing));
    *bad.lock().unwrap() = true;
    assert_eq!(read().await["state"], "unavailable");
    assert!(id.prepare_source(&delivery, &target).await.is_err());
    assert_eq!(
        git.operations(),
        [
            "candidate.create",
            "publish",
            "operation.show",
            "capabilities",
            "operation.show",
            "operation.show",
            "candidate.create"
        ]
    );
    assert!(mock.seen().is_empty());
}

#[tokio::test]
async fn missing_retained_checkpoint_objects_or_handle_request_reupload_before_dispatch() {
    use crate::retained_publication::{RetainedCheckpoint, pre_dispatch_issue};

    for code in ["object_unavailable", "retention_not_found", "transport"] {
        let mut id = identity();
        let handle = Uuid::new_v4();
        id.checkpoint = Some(RetainedCheckpoint {
            receipt_id: Uuid::new_v4(),
            retention_handle: handle,
        });
        let head = id.head.clone();
        let git = FakeGit::start(move |request| {
            assert_eq!(request["operation"], "candidate.create");
            assert_eq!(
                request["params"]["sources"],
                json!([
                    {"oid":{"algorithm":"sha1","hex":head},"retention_handle":handle}
                ])
            );
            json!({"error":{"code":code,"message":"private Git detail"}})
        });
        let (delivery, _) = delivery(&git).await;
        let step = id.prepare_source(&delivery, &target()).await.unwrap_err();
        if code == "transport" {
            assert!(matches!(step, Step::Retry(_)));
        } else {
            let completion = done(step);
            assert_eq!(completion.outcome, "refused");
            let note = format!(
                "{}: {}",
                completion.diagnostic.unwrap(),
                completion.detail.unwrap()
            );
            let (reason, _, action) = pre_dispatch_issue(&note).unwrap();
            assert_eq!(reason, code);
            assert!(action.contains("re-upload"));
            assert!(!note.contains("private Git detail"));
        }
        assert_eq!(git.operations(), ["candidate.create"]);
    }
}

#[test]
fn exact_identity_and_repository_binding_cannot_be_substituted() {
    let id = identity();
    let original = request(&id);
    assert!(id.matches(&original, &TASK.to_string()));
    assert!(id.matches_target(&original, &target()));
    for field in ["project_id", "task_id", "attempt_id", "result_id"] {
        let mut changed = original.clone();
        changed["result_ready"][field] = json!(Uuid::new_v4());
        assert!(!id.matches(&changed, &TASK.to_string()), "{field}");
    }
    for field in ["project", "task", "result_head"] {
        let mut changed = original.clone();
        changed[field] = json!("other");
        assert!(!id.matches(&changed, &TASK.to_string()), "{field}");
    }
    assert!(!id.matches(&original, &Uuid::new_v4().to_string()));
    let mut changed = target();
    changed.git.repository_id = Uuid::new_v4();
    assert!(!id.matches_target(&original, &changed));
    changed = target();
    changed.git.binding_generation += 1;
    assert!(!id.matches_target(&original, &changed));
    changed = target();
    changed.github.name = "another".into();
    assert!(!id.matches_target(&original, &changed));
}
#[tokio::test]
async fn uncertain_success_reconciles_the_original_generation_without_any_push() {
    let original = Uuid::from_u128(9);
    let git = FakeGit::start(move |r| {
        assert_eq!(r["operation"], "operation.reconcile");
        assert_eq!(
            r["params"],
            json!({"target_operation_id":original,"expected_generation":7})
        );
        json!({"target_operation_id":original,"resolution":{"outcome":"already_present","observed_target":{"algorithm":"sha1","hex":sha('a')},
            "caused_by_this_operation":false,"observed_at":"2026-11-25T15:00:00Z"}})
    });
    let (delivery, mock) = delivery(&git).await;
    let journal = json!({"status":"pending","phase":"indeterminate","generation":7});
    let result = delivery
        .reconcile_publication(&target(), Uuid::new_v4(), original, &sha('a'), &journal)
        .await;
    assert_eq!(result["state"], "published");
    assert_eq!(result["caused_by_this_operation"], false);
    for journal in [
        json!({"status":"complete","phase":"complete","outcome":"rejected"}),
        json!({"state":"unavailable"}),
        json!({"status":"pending","phase":"queued","generation":7}),
    ] {
        assert_eq!(
            delivery
                .reconcile_publication(&target(), Uuid::new_v4(), original, &sha('a'), &journal)
                .await["state"],
            "held"
        );
    }
    assert_eq!(git.operations(), ["operation.reconcile"]);
    assert!(mock.seen().is_empty());
}
#[tokio::test]
async fn moved_remote_and_ambiguous_reconcile_remain_uncertain() {
    let original = Uuid::from_u128(9);
    let git = FakeGit::start(
        move |_| json!({"target_operation_id":original,"outcome":"indeterminate", "observed_target":{"algorithm":"sha1","hex":sha('b')}}),
    );
    let (delivery, _) = delivery(&git).await;
    let result = delivery
        .reconcile_publication(
            &target(),
            Uuid::new_v4(),
            original,
            &sha('a'),
            &json!({"status":"pending","phase":"dispatched","generation":2}),
        )
        .await;
    assert_eq!(
        result,
        json!({"state":"held","reason":"operation_indeterminate"})
    );
    assert_eq!(git.operations(), ["operation.reconcile"]);
}
#[tokio::test]
async fn publisher_inspection_preserves_the_original_request_and_bounds_rejection_evidence() {
    let original = Uuid::from_u128(9);
    let git = FakeGit::start(move |r| {
        if r["operation"] == "capabilities" {
            return json!({"capability_tokens":["publication_rejection_classification_v1"]});
        }
        let mut reply = json!({"version":1,"id":original,"generation":2,"status":"complete","phase":"complete",
        "payload":{"operation":"publish","repository_id":target().git.repository_id,"expected_binding_generation":3,
            "params":{"source_ref":task_branch(TASK),"target":task_branch(TASK),"expected_source":{"algorithm":"sha1","hex":sha('a')},
            "expected_old":{"algorithm":"sha1","hex":"0".repeat(40)}}},
        "result":{"outcome":"rejected","reason":"remote_rejected","stderr":"private publisher output"}});
        reply["payload_hash"] = json!(crate::digest(&reply["payload"]).unwrap());
        reply
    });
    let (delivery, mock) = delivery(&git).await;
    let evidence = delivery
        .inspect_publication(&target(), original, TASK, None, &sha('a'))
        .await;
    assert_eq!(evidence["operation_id"], original.to_string());
    assert_eq!(evidence["reason"], "remote_rejected");
    assert!(!evidence.to_string().contains("private publisher output"));
    let wrong = delivery
        .inspect_publication(&target(), original, TASK, None, &sha('b'))
        .await;
    assert_eq!(wrong["state"], "unavailable");
    // Which read failed is bounded: a protocol mismatch is not a transport outage.
    assert_eq!(wrong["failure"], "git_protocol");
    assert_eq!(
        git.operations(),
        ["operation.show", "capabilities", "operation.show"]
    );
    assert_eq!(
        git.request(0)["params"]["target_operation_id"],
        original.to_string()
    );
    assert!(mock.seen().is_empty());
}

#[tokio::test]
async fn private_journal_cannot_disclose_a_cross_binding_or_changed_request() {
    let original = Uuid::from_u128(9);
    let corrupt = Arc::new(Mutex::new((String::new(), Value::Null)));
    let mode = corrupt.clone();
    let git = FakeGit::start(move |r| {
        if r["operation"] == "capabilities" {
            return json!({});
        }
        let mut payload = json!({"operation":"publish","repository_id":target().git.repository_id,"expected_binding_generation":3,
            "params":{"source_ref":task_branch(TASK),"target":task_branch(TASK),"expected_source":{"algorithm":"sha1","hex":sha('a')},
            "expected_old":{"algorithm":"sha1","hex":"0".repeat(40)}}});
        let (path, value) = mode.lock().unwrap().clone();
        if let Some(field) = path.strip_prefix("params.") {
            payload["params"][field] = value.clone();
        } else if path != "payload_hash" {
            payload[&path] = value.clone();
        }
        let hash = if path == "payload_hash" {
            value
        } else {
            json!(crate::digest(&payload).unwrap())
        };
        json!({"version":1,"id":original,"generation":1,"status":"pending","phase":"indeterminate","payload":payload,"payload_hash":hash})
    });
    let (delivery, _) = delivery(&git).await;
    for (path, value) in [
        ("repository_id", json!(Uuid::new_v4())),
        ("expected_binding_generation", json!(4)),
        ("operation", json!("ref.delete")),
        ("params.source_ref", json!("refs/heads/aq/other")),
        ("params.target", json!("refs/heads/main")),
        (
            "params.expected_source",
            json!({"algorithm":"sha1","hex":sha('b')}),
        ),
        (
            "params.expected_old",
            json!({"algorithm":"sha1","hex":sha('c')}),
        ),
        ("params.force", json!(true)),
        ("payload_hash", json!("f".repeat(64))),
    ] {
        *corrupt.lock().unwrap() = (path.into(), value);
        let evidence = delivery
            .inspect_publication(&target(), original, TASK, None, &sha('a'))
            .await;
        assert_eq!(evidence["state"], "unavailable", "{path}");
        assert!(evidence.get("payload").is_none());
    }
    assert!(git.operations().iter().all(|op| op == "operation.show"));
}

fn journal_reply(operation: Uuid, status: &str, outcome: Value) -> Value {
    let payload = json!({"operation":"publish","repository_id":target().git.repository_id,"expected_binding_generation":3,
        "params":{"source_ref":task_branch(TASK),"target":task_branch(TASK),"expected_source":{"algorithm":"sha1","hex":sha('a')},
        "expected_old":{"algorithm":"sha1","hex":"0".repeat(40)}}});
    json!({"version":1,"id":operation,"generation":2,"status":status,
        "phase":if status == "pending" {"indeterminate"} else {"complete"},
        "payload_hash":crate::digest(&payload).unwrap(),"payload":payload,"result":outcome})
}
#[tokio::test]
async fn contradictory_journal_errors_never_become_success_or_definitive_rejection() {
    let original = Uuid::from_u128(9);
    let state = Arc::new(Mutex::new(Value::Null));
    let reply = state.clone();
    let git = FakeGit::start(move |r| {
        if r["operation"] == "capabilities" {
            json!({"capability_tokens":["publication_rejection_classification_v1"]})
        } else {
            reply.lock().unwrap().clone()
        }
    });
    let (delivery, mock) = delivery(&git).await;
    let applied = json!({"outcome":"applied","target":task_branch(TASK),
        "old":{"algorithm":"sha1","hex":"0".repeat(40)},
        "new":{"algorithm":"sha1","hex":sha('a')},"acknowledged_at":"2026-11-25T15:00:00Z"});
    let rejected =
        json!({"outcome":"rejected","reason":"remote_rejected","rejection_class":"hook_declined"});
    let present = json!({"outcome":"already_present","observed_target":{"algorithm":"sha1","hex":sha('a')},
        "observed_at":"2026-11-25T15:00:00Z","caused_by_this_operation":false});
    for status in ["complete", "failed"] {
        for outcome in [&applied, &rejected, &present] {
            let mut response = journal_reply(original, status, outcome.clone());
            response["error"] =
                json!({"code":"operation_indeterminate","message":"private journal error"});
            *state.lock().unwrap() = response;
            let journal = delivery
                .inspect_publication(&target(), original, TASK, None, &sha('a'))
                .await;
            assert_eq!(journal["outcome"], "indeterminate", "{status}: {outcome}");
            assert_eq!(journal["published"], false);
            assert!(journal["receipt"].is_null());
            assert!(journal["reason"].is_null());
            assert!(journal["rejection_class"].is_null());
            assert_eq!(journal["classification_record"], "not_recorded");
            assert_eq!(journal["error_code"], "operation_indeterminate");
            assert!(!journal.to_string().contains("private journal error"));
            let recovered = delivery
                .reconcile_publication(&target(), Uuid::new_v4(), original, &sha('a'), &journal)
                .await;
            assert_eq!(recovered["state"], "held");
        }
    }
    // A recorded null error is normal for a successful journal, not a transport error.
    let mut response = journal_reply(original, "complete", applied);
    response["error"] = Value::Null;
    *state.lock().unwrap() = response;
    let journal = delivery
        .inspect_publication(&target(), original, TASK, None, &sha('a'))
        .await;
    assert_eq!(journal["published"], true);
    assert!(
        git.operations()
            .iter()
            .all(|op| matches!(op.as_str(), "operation.show" | "capabilities"))
    );
    assert!(mock.seen().is_empty());
}
#[tokio::test]
async fn historical_operation_ids_are_inspected_separately_and_unknown_phase_text_is_not_disclosed()
{
    let operations = [
        "dfd8cb53-9b5e-833c-bfe8-f32b36408c66",
        "de4542bf-b430-8e57-a85e-9eb6f957679d",
        "f7f30714-360d-84d3-9506-94aaf6d76f42",
        "72024a5d-7cd8-8af6-a442-9b4d0ac8c0a2",
    ]
    .map(|id| Uuid::parse_str(id).unwrap());
    let git = FakeGit::start(move |r| {
        if r["operation"] == "capabilities" {
            return json!({});
        }
        let id = Uuid::parse_str(r["params"]["target_operation_id"].as_str().unwrap()).unwrap();
        assert!(operations.contains(&id));
        let mut reply = journal_reply(id, "pending", Value::Null);
        reply["phase"] = json!("private_phase_text");
        reply
    });
    let (delivery, _) = delivery(&git).await;
    for original in operations {
        let evidence = delivery
            .inspect_publication(&target(), original, TASK, None, &sha('a'))
            .await;
        assert_eq!(evidence["operation_id"], original.to_string());
        assert_eq!(evidence["outcome"], "indeterminate");
        assert!(evidence["phase"].is_null());
        assert!(!evidence.to_string().contains("private_phase_text"));
        assert_eq!(
            delivery
                .reconcile_publication(&target(), Uuid::new_v4(), original, &sha('a'), &evidence)
                .await["state"],
            "held"
        );
    }
    assert!(
        git.operations()
            .iter()
            .all(|op| matches!(op.as_str(), "operation.show" | "capabilities"))
    );
}
#[tokio::test]
async fn a_separate_tasks_original_journal_cannot_be_read_through_another_retained_result() {
    // Owner-relayed identities in a synthetic socket fixture, not live evidence.
    let task = Uuid::parse_str("a3c72f06-d1a6-428e-bf67-b0f1c734a8c9").unwrap();
    let source = "3bed9a998cd64766f0cdcd0f0da636af21f66da3";
    let originals = [
        "3eed25ec-1f83-850e-b983-b0a718b1e9f5",
        "baf61f21-bce8-8713-a57c-74aed3f3212b",
    ]
    .map(|id| Uuid::parse_str(id).unwrap());
    let git = FakeGit::start(move |r| {
        if r["operation"] == "capabilities" {
            return json!({});
        }
        let id = Uuid::parse_str(r["params"]["target_operation_id"].as_str().unwrap()).unwrap();
        assert!(originals.contains(&id));
        let mut reply = journal_reply(id, "pending", Value::Null);
        reply["payload"]["params"]["source_ref"] = json!(task_branch(task));
        reply["payload"]["params"]["target"] = json!(task_branch(task));
        reply["payload"]["params"]["expected_source"]["hex"] = json!(source);
        reply["payload_hash"] = json!(crate::digest(&reply["payload"]).unwrap());
        reply
    });
    let (delivery, _) = delivery(&git).await;
    for original in originals {
        let evidence = delivery
            .inspect_publication(&target(), original, task, None, source)
            .await;
        assert_eq!(evidence["operation_id"], original.to_string());
        assert_eq!(evidence["expected_source"], source);
        for (other_task, other_source) in [(TASK, source), (task, sha('a').as_str())] {
            let refused = delivery
                .inspect_publication(&target(), original, other_task, None, other_source)
                .await;
            assert_eq!(refused["state"], "unavailable");
            assert!(refused.get("payload").is_none());
        }
    }
    assert!(
        git.operations()
            .iter()
            .all(|op| matches!(op.as_str(), "operation.show" | "capabilities"))
    );
}
#[tokio::test]
async fn rejection_class_requires_runtime_capability_and_a_definitive_original_outcome() {
    let original = Uuid::from_u128(9);
    let state = Arc::new(Mutex::new((json!({}), Value::Null)));
    let reply = state.clone();
    let git = FakeGit::start(move |r| {
        let (capability, journal) = reply.lock().unwrap().clone();
        if r["operation"] == "capabilities" {
            capability
        } else {
            journal
        }
    });
    let (delivery, _) = delivery(&git).await;
    for (supported, status, class, expected) in [
        (
            true,
            "complete",
            Some("hook_declined"),
            Some("hook_declined"),
        ),
        (
            true,
            "complete",
            Some("non_fast_forward"),
            Some("non_fast_forward"),
        ),
        (true, "complete", Some("stale_lease"), Some("stale_lease")),
        (true, "complete", Some("unknown"), Some("unknown")),
        (false, "complete", Some("hook_declined"), None),
        (true, "complete", None, None),
        (true, "pending", Some("hook_declined"), None),
        (
            true,
            "complete",
            Some("private arbitrary text"),
            Some("unknown"),
        ),
    ] {
        let capabilities = json!({"capability_tokens":if supported { vec!["publication_rejection_classification_v1"] } else { vec![] }});
        let outcome = json!({"outcome":"rejected","reason":"remote_rejected","rejection_class":class,"stderr":"never disclose"});
        *state.lock().unwrap() = (capabilities, journal_reply(original, status, outcome));
        let evidence = delivery
            .inspect_publication(&target(), original, TASK, None, &sha('a'))
            .await;
        assert_eq!(evidence["rejection_class"], json!(expected));
        assert_eq!(
            evidence["classification_record"],
            if expected.is_some() {
                "recorded"
            } else {
                "not_recorded"
            }
        );
        assert_eq!(
            evidence["classification_capability"],
            if supported {
                "supported"
            } else {
                "unsupported"
            }
        );
        assert!(!evidence.to_string().contains("never disclose"));
        if status == "pending" {
            assert_eq!(evidence["outcome"], "indeterminate");
            assert!(evidence["reason"].is_null());
        }
    }
    // A token in an unrelated field is not the runtime's advertised capability.
    *state.lock().unwrap() = (
        json!({"features":["publication_rejection_classification_v1"]}),
        journal_reply(
            original,
            "complete",
            json!({"outcome":"rejected","reason":"remote_rejected","rejection_class":"hook_declined"}),
        ),
    );
    let evidence = delivery
        .inspect_publication(&target(), original, TASK, None, &sha('a'))
        .await;
    assert_eq!(evidence["classification_capability"], "unsupported");
    assert!(evidence["rejection_class"].is_null());
    assert!(
        git.operations()
            .iter()
            .all(|op| matches!(op.as_str(), "operation.show" | "capabilities"))
    );
}
#[tokio::test]
async fn original_success_is_recovered_only_with_valid_bound_oids_and_time() {
    let original = Uuid::from_u128(9);
    let state = Arc::new(Mutex::new(Value::Null));
    let reply = state.clone();
    let git = FakeGit::start(move |r| {
        if r["operation"] == "capabilities" {
            json!({})
        } else {
            reply.lock().unwrap().clone()
        }
    });
    let (delivery, _) = delivery(&git).await;
    let applied = json!({"outcome":"applied","target":task_branch(TASK),"old":{"algorithm":"sha1","hex":"0".repeat(40)},
        "new":{"algorithm":"sha1","hex":sha('a')},"acknowledged_at":"2026-11-25T15:00:00Z"});
    let mut wrong = applied.clone();
    wrong["new"]["hex"] = json!(sha('b'));
    let mut missing_time = applied.clone();
    missing_time
        .as_object_mut()
        .unwrap()
        .remove("acknowledged_at");
    for (outcome, published) in [(applied, true), (wrong, false), (missing_time, false)] {
        *state.lock().unwrap() = journal_reply(original, "complete", outcome);
        let journal = delivery
            .inspect_publication(&target(), original, TASK, None, &sha('a'))
            .await;
        assert_eq!(journal["published"], published);
        let recovered = delivery
            .reconcile_publication(&target(), Uuid::new_v4(), original, &sha('a'), &journal)
            .await;
        assert_eq!(
            recovered["state"],
            if published { "published" } else { "held" }
        );
        if published {
            assert_eq!(recovered["caused_by_this_operation"], false);
            assert_eq!(journal["receipt"]["outcome"], "applied");
            assert_eq!(journal["receipt"]["target"], task_branch(TASK));
            assert_eq!(journal["receipt"]["new"]["hex"], sha('a'));
            assert_eq!(journal["receipt"]["old"]["hex"], "0".repeat(40));
            assert!(journal["receipt"]["acknowledged_at"].as_str().is_some());
        } else {
            assert!(journal["receipt"].is_null());
            assert_eq!(journal["outcome"], "indeterminate");
        }
    }
    assert!(
        git.operations()
            .iter()
            .all(|op| matches!(op.as_str(), "operation.show" | "capabilities"))
    );
}

#[tokio::test]
async fn original_containment_receipt_is_recovered_without_republication_or_causation() {
    let original = Uuid::from_u128(9);
    let state = Arc::new(Mutex::new(Value::Null));
    let reply = state.clone();
    let git = FakeGit::start(move |r| {
        if r["operation"] == "capabilities" {
            json!({})
        } else {
            reply.lock().unwrap().clone()
        }
    });
    let (delivery, mock) = delivery(&git).await;
    let present = json!({"outcome":"already_present","observed_target":{"algorithm":"sha1","hex":sha('b'),"private_field":"private publisher metadata"},
        "observed_at":"2026-11-25T15:00:00Z","caused_by_this_operation":false});
    for (field, value, published) in [
        ("observed_target", present["observed_target"].clone(), true),
        (
            "observed_target",
            json!({"algorithm":"sha1","hex":"0".repeat(40)}),
            false,
        ),
        (
            "observed_target",
            json!({"algorithm":"sha256","hex":sha('b')}),
            false,
        ),
        ("caused_by_this_operation", json!(true), false),
        ("observed_at", Value::Null, false),
    ] {
        let mut outcome = present.clone();
        outcome[field] = value;
        *state.lock().unwrap() = journal_reply(original, "complete", outcome);
        let journal = delivery
            .inspect_publication(&target(), original, TASK, None, &sha('a'))
            .await;
        assert_eq!(journal["published"], published, "{field}");
        let recovered = delivery
            .reconcile_publication(&target(), Uuid::new_v4(), original, &sha('a'), &journal)
            .await;
        assert_eq!(
            recovered["state"],
            if published { "published" } else { "held" }
        );
        if published {
            assert_eq!(
                journal["receipt"]["observed_target"],
                json!({"algorithm":"sha1","hex":sha('b')})
            );
            assert!(!journal.to_string().contains("private publisher metadata"));
            assert_eq!(journal["receipt"]["caused_by_this_operation"], false);
            assert_eq!(recovered["head"], sha('a'));
            assert_eq!(recovered["caused_by_this_operation"], false);
        } else {
            assert!(journal["receipt"].is_null());
        }
    }
    assert!(
        git.operations()
            .iter()
            .all(|op| matches!(op.as_str(), "operation.show" | "capabilities"))
    );
    assert!(mock.seen().is_empty());
}

#[tokio::test]
async fn reconciliation_requires_one_unambiguous_receipt_and_bounds_observation_time() {
    let original = Uuid::from_u128(9);
    let state = Arc::new(Mutex::new(Value::Null));
    let reply = state.clone();
    let git = FakeGit::start(move |r| {
        assert_eq!(r["operation"], "operation.reconcile");
        assert_eq!(
            r["params"],
            json!({"target_operation_id":original,"expected_generation":7})
        );
        reply.lock().unwrap().clone()
    });
    let (delivery, mock) = delivery(&git).await;
    // Fractional digits accepted by RFC3339 parsing must not escape the receipt bound.
    let long_time = format!("2026-11-25T15:00:00.{}Z", "0".repeat(20_000));
    let present = json!({"target_operation_id":original,"resolution":{"outcome":"already_present",
        "observed_target":{"algorithm":"sha1","hex":sha('b')},"observed_at":long_time,"caused_by_this_operation":false}});
    for (field, value, published) in [
        ("outcome", Value::Null, true),
        ("outcome", json!("indeterminate"), false),
        ("outcome", json!("already_present"), false),
        ("target_operation_id", json!(Uuid::new_v4()), false),
        ("resolution.outcome", json!("applied"), false),
        ("resolution.caused_by_this_operation", json!(true), false),
        ("resolution.observed_at", Value::Null, false),
        (
            "resolution.observed_target",
            json!({"algorithm":"sha1","hex":"0".repeat(40)}),
            false,
        ),
    ] {
        let mut response = present.clone();
        if let Some(field) = field.strip_prefix("resolution.") {
            response["resolution"][field] = value;
        } else {
            response[field] = value;
        }
        *state.lock().unwrap() = response;
        let observation = delivery
            .reconcile_publication(
                &target(),
                Uuid::new_v4(),
                original,
                &sha('a'),
                &json!({"status":"pending","phase":"indeterminate","generation":7}),
            )
            .await;
        assert_eq!(
            observation["state"],
            if published { "published" } else { "held" },
            "{field}"
        );
        assert!(observation.to_string().len() < 1024);
        if published {
            assert_eq!(observation["observed_head"], sha('b'));
            assert_eq!(observation["head"], sha('a'));
            assert_eq!(observation["observed_at"], "2026-11-25T15:00:00+00:00");
            assert_eq!(observation["caused_by_this_operation"], false);
        }
    }
    assert!(
        git.operations()
            .iter()
            .all(|op| op == "operation.reconcile")
    );
    assert!(mock.seen().is_empty());
}
/// Task 118ca164: the server dropped aq-git's `intent` phase, and a journal aq-git
/// does not hold read the same as an unreachable aq-git.
#[tokio::test]
async fn a_pre_dispatch_intent_and_an_absent_journal_are_inspected_as_such_without_any_push() {
    let intent = Uuid::from_u128(9);
    let absent = Uuid::from_u128(10);
    let unreachable = Uuid::from_u128(11);
    let uploading = Uuid::from_u128(12);
    let git = FakeGit::start(move |r| {
        if r["operation"] == "capabilities" {
            return json!({});
        }
        let id = Uuid::parse_str(r["params"]["target_operation_id"].as_str().unwrap()).unwrap();
        if id == absent {
            return json!({"error":{"code":"operation_not_found","message":"unknown operation"}});
        }
        if id == unreachable {
            return json!({"error":{"code":"remote_unreachable","message":"private text"}});
        }
        let mut reply = journal_reply(id, "pending", Value::Null);
        reply["phase"] = json!(if id == uploading {
            "lfs_range_validated"
        } else {
            "intent"
        });
        reply
    });
    let (delivery, mock) = delivery(&git).await;
    let journal = delivery
        .inspect_publication(&target(), intent, TASK, None, &sha('a'))
        .await;
    assert_eq!(journal["status"], "pending");
    assert_eq!(journal["phase"], "intent");
    assert_eq!(journal["published"], false);
    assert_eq!(journal["expected_source"], sha('a'));
    assert!(journal["expected_old"].is_null());
    assert!(crate::retained_publication::resume::pre_dispatch_intent(
        &journal
    ));
    let upload = delivery
        .inspect_publication(&target(), uploading, TASK, None, &sha('a'))
        .await;
    assert_eq!(upload["phase"], "lfs_range_validated");
    assert!(crate::retained_publication::resume::pre_dispatch_intent(
        &upload
    ));
    // Observation alone never resolves an intent: it was never dispatched.
    assert_eq!(
        delivery
            .reconcile_publication(&target(), Uuid::new_v4(), intent, &sha('a'), &journal)
            .await["state"],
        "held"
    );
    let missing = delivery
        .inspect_publication(&target(), absent, TASK, None, &sha('a'))
        .await;
    assert_eq!(missing["state"], "absent");
    assert_eq!(missing["operation_id"], absent.to_string());
    let unread = delivery
        .inspect_publication(&target(), unreachable, TASK, None, &sha('a'))
        .await;
    assert_eq!(unread["state"], "unavailable");
    assert!(!unread.to_string().contains("private text"));
    assert!(
        git.operations()
            .iter()
            .all(|op| matches!(op.as_str(), "operation.show" | "capabilities"))
    );
    assert!(mock.seen().is_empty());
}

/// Task 384d1ac2: `result.publication.re_lease` reads strict ancestry in
/// central aq-git, and publishes under the forge head as a fast-forward only:
/// the request carries no `update: replace`, so aq-git cannot force it.
#[tokio::test]
async fn a_re_lease_reads_central_ancestry_and_publishes_only_as_a_fast_forward() {
    use crate::commands::RefPublication;

    let id = identity();
    let lease = sha('b');
    let operation = Uuid::new_v4();
    let git = FakeGit::start(move |r| match r["operation"].as_str().unwrap() {
        "contains" if r["params"]["ancestor"]["hex"] == sha('d') => {
            json!({"error":{"code":"object_unavailable","message":"no such commit"}})
        }
        "contains" => json!({"contains": r["params"]["ancestor"]["hex"] == sha('b'),
            "semantics":"strict_commit_ancestry_v1"}),
        "publish" => json!({"outcome":"applied","target":task_branch(TASK),
            "old":r["params"]["expected_old"],"new":r["params"]["expected_source"],
            "acknowledged_at":"2026-12-23T00:00:00Z"}),
        other => panic!("unexpected operation {other}"),
    });
    let (delivery, mock) = delivery(&git).await;
    let port = delivery.git_port();
    let repo = target().git;
    assert!(port.contains(&repo, &lease, &id.head).await.unwrap());
    assert!(!port.contains(&repo, &sha('c'), &id.head).await.unwrap());
    let missing = port.contains(&repo, &sha('d'), &id.head).await.unwrap_err();
    assert_eq!(missing.code, "object_unavailable");
    assert_eq!(
        git.request(0)["params"],
        json!({"ancestor":{"algorithm":"sha1","hex":lease},
            "descendant":{"algorithm":"sha1","hex":id.head}})
    );
    let published = port
        .publish_fast_forward(operation, &repo, &task_branch(TASK), &lease, &id.head, None)
        .await
        .unwrap();
    assert_eq!(
        published,
        RefPublication::Published {
            head: id.head.clone()
        }
    );
    let push = git.request(3);
    assert_eq!(push["operation"], "publish");
    assert_eq!(push["operation_id"], json!(operation));
    assert_eq!(
        push["params"],
        json!({"source_ref":task_branch(TASK),"target":task_branch(TASK),
            "expected_old":{"algorithm":"sha1","hex":lease},
            "expected_source":{"algorithm":"sha1","hex":id.head}})
    );
    assert!(push["params"].get("update").is_none(), "never a replace");
    assert!(mock.seen().is_empty(), "no forge call");
}
