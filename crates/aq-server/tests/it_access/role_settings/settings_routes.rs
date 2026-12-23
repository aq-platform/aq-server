use super::*;

#[tokio::test]
async fn the_routing_document_is_saved_replayed_and_fenced_over_http() {
    const PATH: &str = "/api/settings/routing-document";
    let f = started().await;
    let (status, body) = f.owner().get(PATH).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"markdown": "", "revision": "0"}));
    let (status, _) = f.viewer_read().get(PATH).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer does not read it");

    let put = json!({"markdown": "Route a one-line fix to simple-low.",
        "expected_revision": "0", "operation_id": Uuid::new_v4()});
    let (status, body) = f.viewer().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = f.owner().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "csrf_rejected");
    let before = f.active().await;
    let (status, saved) = f.owner_write().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    // Saving it compiles nothing: the same snapshot stays active, and the digest
    // names the stored text, not that snapshot.
    assert_ne!(saved["digest"], json!(before.1));
    assert_eq!(f.active().await.1, before.1);
    let (_, read) = f.owner().get(PATH).await;
    assert_eq!(
        read,
        json!({"markdown": "Route a one-line fix to simple-low.", "revision": saved["revision"]})
    );

    // The same operation again answers as the first time and saves nothing.
    let (status, again) = f.owner_write().put(PATH, put.clone()).await;
    assert_eq!((status, &again), (StatusCode::OK, &saved));
    // The operation id with another text is a conflict.
    let mut other = put.clone();
    other["markdown"] = json!("Something else.");
    let (status, body) = f.owner_write().put(PATH, other).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    // A save from a stale read is a conflict and changes nothing.
    let stale =
        json!({"markdown": "Late.", "expected_revision": "0", "operation_id": Uuid::new_v4()});
    let (status, body) = f.owner_write().put(PATH, stale).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(f.owner().get(PATH).await.1, read);
    // A next save names the revision it read.
    let next = json!({"markdown": "", "expected_revision": saved["revision"],
        "operation_id": Uuid::new_v4()});
    let (status, body) = f.owner_write().put(PATH, next).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The store reads what the route saved (the authoring host reads this).
    let (markdown, revision) = settings::routing_document(&f.pool).await.unwrap();
    assert_eq!(
        (markdown.as_str(), revision.to_string()),
        ("", body["revision"].as_str().unwrap().to_owned())
    );
    // A document over the store's document limit is refused.
    let limit = StoreLimits::default().documents.max_document_bytes;
    let big = json!({"markdown": "x".repeat(limit + 1), "expected_revision": body["revision"],
        "operation_id": Uuid::new_v4()});
    let (status, body) = f.owner_write().put(PATH, big).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn the_supervisor_document_is_saved_replayed_and_fenced_over_http() {
    const PATH: &str = "/api/settings/supervisor-document";
    let f = started().await;
    // Empty by default: project supervisors use the compiled role text.
    let (status, body) = f.owner().get(PATH).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"markdown": "", "revision": "0"}));
    let (status, _) = f.viewer_read().get(PATH).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer does not read it");

    let put = json!({"markdown": "Keep {label} moving.",
        "expected_revision": "0", "operation_id": Uuid::new_v4()});
    let (status, body) = f.viewer().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = f.owner().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "csrf_rejected");
    let before = f.active().await;
    let (status, saved) = f.owner_write().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(f.active().await.1, before.1, "it compiles nothing");
    let (_, read) = f.owner().get(PATH).await;
    assert_eq!(
        read,
        json!({"markdown": "Keep {label} moving.", "revision": saved["revision"]})
    );
    let (_, routing) = f.owner().get("/api/settings/routing-document").await;
    assert_eq!(routing, json!({"markdown": "", "revision": "0"}));
    // The same operation again answers as the first time; its id with another
    // text, or a save from a stale read, is a conflict and changes nothing.
    let (status, again) = f.owner_write().put(PATH, put.clone()).await;
    assert_eq!((status, &again), (StatusCode::OK, &saved));
    let mut other = put.clone();
    other["markdown"] = json!("Something else.");
    assert_eq!(
        f.owner_write().put(PATH, other).await.0,
        StatusCode::CONFLICT
    );
    let stale =
        json!({"markdown": "Late.", "expected_revision": "0", "operation_id": Uuid::new_v4()});
    assert_eq!(
        f.owner_write().put(PATH, stale).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(f.owner().get(PATH).await.1, read);
    // What a supervisor turn reads is what the route saved.
    let mut conn = f.pool.acquire().await.unwrap();
    let (markdown, revision) = settings::supervisor_document(&mut conn).await.unwrap();
    assert_eq!(
        (markdown.as_str(), revision.to_string()),
        (
            "Keep {label} moving.",
            saved["revision"].as_str().unwrap().to_owned()
        )
    );
    // It goes into every installed turn, so it is bounded below the store's limit.
    let big = json!({"markdown": "x".repeat(16_385), "expected_revision": saved["revision"],
        "operation_id": Uuid::new_v4()});
    let (status, body) = f.owner_write().put(PATH, big).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let next = json!({"markdown": "", "expected_revision": saved["revision"],
        "operation_id": Uuid::new_v4()});
    let (status, body) = f.owner_write().put(PATH, next).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(f.owner().get(PATH).await.1["markdown"], "");
}

#[tokio::test]
async fn the_delivery_document_is_saved_replayed_and_fenced_over_http() {
    const PATH: &str = "/api/settings/delivery-document";
    let f = started().await;
    // Empty by default: no delivery policy.
    let (status, body) = f.owner().get(PATH).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"markdown": "", "revision": "0"}));
    let (status, _) = f.viewer_read().get(PATH).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer does not read it");

    let put = json!({"markdown": "Merge when the checks pass.",
        "expected_revision": "0", "operation_id": Uuid::new_v4()});
    let (status, body) = f.viewer().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = f.owner().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "csrf_rejected");
    let before = f.active().await;
    let (status, saved) = f.owner_write().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    // Saving it compiles nothing: the same snapshot stays active, and the digest
    // names the stored text, not that snapshot.
    assert_ne!(saved["digest"], json!(before.1));
    assert_eq!(f.active().await.1, before.1);
    let (_, read) = f.owner().get(PATH).await;
    assert_eq!(
        read,
        json!({"markdown": "Merge when the checks pass.", "revision": saved["revision"]})
    );
    // The routing document is a separate place and is unchanged.
    let (_, routing) = f.owner().get("/api/settings/routing-document").await;
    assert_eq!(routing, json!({"markdown": "", "revision": "0"}));

    // The same operation again answers as the first time and saves nothing.
    let (status, again) = f.owner_write().put(PATH, put.clone()).await;
    assert_eq!((status, &again), (StatusCode::OK, &saved));
    // The operation id with another text is a conflict.
    let mut other = put.clone();
    other["markdown"] = json!("Something else.");
    let (status, body) = f.owner_write().put(PATH, other).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    // A save from a stale read is a conflict and changes nothing.
    let stale =
        json!({"markdown": "Late.", "expected_revision": "0", "operation_id": Uuid::new_v4()});
    let (status, body) = f.owner_write().put(PATH, stale).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(f.owner().get(PATH).await.1, read);
    // A next save names the revision it read.
    let next = json!({"markdown": "", "expected_revision": saved["revision"],
        "operation_id": Uuid::new_v4()});
    let (status, body) = f.owner_write().put(PATH, next).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (markdown, revision) = settings::delivery_document(&f.pool).await.unwrap();
    assert_eq!(
        (markdown.as_str(), revision.to_string()),
        ("", body["revision"].as_str().unwrap().to_owned())
    );
    // A document over the store's document limit is refused.
    let limit = StoreLimits::default().documents.max_document_bytes;
    let big = json!({"markdown": "x".repeat(limit + 1), "expected_revision": body["revision"],
        "operation_id": Uuid::new_v4()});
    let (status, body) = f.owner_write().put(PATH, big).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // The body must be a markdown text and nothing else.
    let wrong = json!({"limits": {}, "expected_revision": "0", "operation_id": Uuid::new_v4()});
    let (status, _) = f.owner_write().put(PATH, wrong).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_delivery_limits_are_defaulted_validated_and_fenced_over_http() {
    use aq_role_settings::delivery::DeliveryLimits;
    const PATH: &str = "/api/settings/delivery-limits";
    let f = started().await;
    let defaults = json!({
        "main_sync_interval_ms": 60000, "main_freshness_ms": 30000,
        "decision_repeat_ms": 120000, "longest_check_wait_ms": 3600000,
        "git_transfer_timeout_ms": 600000, "max_push_bytes": 268435456,
        "require_landed_results": true, "check_log_bytes": 16384,
        "longest_merge_queue_wait_ms": 14400000,
        "github_poll_interval_ms": 30000, "publication_refusal_limit": 5,
        "repair_attempt_limit": 2, "pr_head_owner_id": null});
    let (status, body) = f.owner().get(PATH).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"limits": defaults, "revision": "0"}));
    let (status, _) = f.viewer_read().get(PATH).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer does not read them");

    let mut changed = defaults.clone();
    changed["main_sync_interval_ms"] = json!(15000);
    changed["github_poll_interval_ms"] = json!(120000);
    changed["repair_attempt_limit"] = json!(3);
    changed["pr_head_owner_id"] = json!(1234);
    let put = json!({"limits": changed, "expected_revision": "0",
        "operation_id": Uuid::new_v4()});
    let (status, body) = f.viewer().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = f.owner().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let before = f.active().await;
    let (status, saved) = f.owner_write().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(f.active().await.1, before.1, "nothing is compiled");
    let (_, read) = f.owner().get(PATH).await;
    assert_eq!(
        read,
        json!({"limits": changed, "revision": saved["revision"]})
    );
    let (limits, revision) = settings::delivery_limits(&f.pool).await.unwrap();
    assert_eq!(limits.main_sync_interval_ms, 15000);
    assert_eq!(limits.github_poll_interval_ms, 120000);
    assert_eq!(limits.repair_attempt_limit, 3);
    assert_eq!(limits.pr_head_owner_id, Some(1234));
    assert_eq!(revision.to_string(), saved["revision"].as_str().unwrap());
    // The store's own limits keep their revision.
    let (_, own) = f.owner().get("/api/settings/profiles/limits").await;
    assert_eq!(own["revision"], "0");

    // The same operation again answers as the first time.
    let (status, again) = f.owner_write().put(PATH, put.clone()).await;
    assert_eq!((status, &again), (StatusCode::OK, &saved));
    // A stale read is a conflict and changes nothing.
    let stale = json!({"limits": defaults, "expected_revision": "0",
        "operation_id": Uuid::new_v4()});
    let (status, body) = f.owner_write().put(PATH, stale).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(f.owner().get(PATH).await.1, read);

    // Invalid limits are refused and store nothing, whatever the fence says.
    let expected = saved["revision"].clone();
    for limits in invalid_delivery_limits(&defaults) {
        let put = json!({"limits": limits, "expected_revision": expected,
            "operation_id": Uuid::new_v4()});
        let (status, body) = f.owner_write().put(PATH, put).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{limits}: {body}");
    }
    assert_eq!(f.owner().get(PATH).await.1, read);
    // Markdown is not a limits body.
    let wrong = json!({"markdown": "x", "expected_revision": expected,
        "operation_id": Uuid::new_v4()});
    let (status, _) = f.owner_write().put(PATH, wrong).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(DeliveryLimits::default().validate(), Ok(()));

    let mut old_client = changed.clone();
    old_client
        .as_object_mut()
        .unwrap()
        .remove("github_poll_interval_ms");
    old_client
        .as_object_mut()
        .unwrap()
        .remove("pr_head_owner_id");
    old_client
        .as_object_mut()
        .unwrap()
        .remove("repair_attempt_limit");
    old_client["main_sync_interval_ms"] = json!(16000);
    let old_put = json!({"limits": old_client, "expected_revision": expected,
        "operation_id": Uuid::new_v4()});
    let (status, old_saved) = f.owner_write().put(PATH, old_put.clone()).await;
    assert_eq!(status, StatusCode::OK, "{old_saved}");
    let (_, old_read) = f.owner().get(PATH).await;
    assert_eq!(old_read["limits"]["main_sync_interval_ms"], 16000);
    assert_eq!(old_read["limits"]["github_poll_interval_ms"], 120000);
    assert_eq!(old_read["limits"]["repair_attempt_limit"], 3);
    assert_eq!(old_read["limits"]["pr_head_owner_id"], 1234);

    changed["github_poll_interval_ms"] = json!(180000);
    changed["repair_attempt_limit"] = json!(4);
    let new_put = json!({"limits": changed, "expected_revision": old_saved["revision"],
        "operation_id": Uuid::new_v4()});
    let (status, new_saved) = f.owner_write().put(PATH, new_put).await;
    assert_eq!(status, StatusCode::OK, "{new_saved}");
    assert_eq!(
        f.owner_write().put(PATH, old_put).await,
        (StatusCode::OK, old_saved)
    );
    let (_, now) = f.owner().get(PATH).await;
    assert_eq!(now["limits"]["github_poll_interval_ms"], 180000);
    assert_eq!(now["limits"]["repair_attempt_limit"], 4);
}

fn invalid_delivery_limits(defaults: &Value) -> Vec<Value> {
    let mut cases = Vec::new();
    for field in defaults.as_object().unwrap().keys() {
        let mut zero = defaults.clone();
        zero[field] = json!(0);
        cases.push(zero);
        let mut huge = defaults.clone();
        huge[field] = json!(u64::MAX);
        cases.push(huge);
        let mut negative = defaults.clone();
        negative[field] = json!(-1);
        cases.push(negative);
        // A field Settings stored before it existed reads as its default.
        if ![
            "require_landed_results",
            "check_log_bytes",
            "longest_merge_queue_wait_ms",
            "github_poll_interval_ms",
            "publication_refusal_limit",
            "repair_attempt_limit",
            "pr_head_owner_id",
        ]
        .contains(&field.as_str())
        {
            let mut missing = defaults.clone();
            missing.as_object_mut().unwrap().remove(field);
            cases.push(missing);
        }
    }
    let mut unknown = defaults.clone();
    unknown["surprise"] = json!(1);
    cases.push(unknown);
    cases
}

#[tokio::test]
async fn the_supervisor_limits_are_defaulted_validated_and_fenced_over_http() {
    const PATH: &str = "/api/settings/supervisor-limits";
    let f = started().await;
    let defaults = json!({
        "digest_interval_ms": 600000, "event_wake_interval_ms": 600000,
        "digest_no_progress_ms": 1800000,
        "digest_repeat_failures": 5, "digest_operation_running_ms": 900000,
        "digest_throughput_window_ms": 21600000, "digest_throughput_drop_pct": 50,
        "digest_stale_finding_ms": 3600000, "digest_repeat_overrides": 3,
        "inputs_per_hour": 30, "redeliver_after_idle_count": 2, "crashloop_restarts": 3,
        "context_renew_tokens": 150000, "credential_ttl_ms": 3600000,
        "wake_task_context_max_bytes": 1536, "document_max_bytes": 16384,
        "heartbeat_stale_ms": 120000, "notes_max_bytes": 65536, "inspect_actions": 50,
        "inspect_terminal_lines": 100, "inspect_terminal_max_bytes": 16384,
        "diagnostics_log_lines": 200, "diagnostics_query_chars": 200,
        "mail_retained_messages": 5000, "server_restart_enabled": 0,
        "server_deploy_enabled": 0, "host_exec_enabled": 0, "server_control_cooldown_ms": 300000,
        "server_control_health_timeout_ms": 120000, "server_control_timeout_ms": 1800000,
        "github_profile": null, "github_projects_enabled": false});
    // The self-healing repair limits and the playbook switches (one literal
    // would pass json!'s recursion limit).
    let more = json!({
        "digest_dependency_wait_ms": 1800000, "repair_failure_count": 2,
        "repair_failure_window_ms": 1800000, "repair_no_progress_ms": 1800000,
        "repair_tasks_per_tick": 8, "repair_evidence_rows": 12, "repair_project": null,
        "repair_workspace_projects": [],
        "playbook_server_deploy_enabled": 0, "playbook_worker_rollout_enabled": 0,
        "playbook_slot_release_enabled": 0, "playbook_slot_recover_enabled": 0,
        "playbook_owner_escalate_enabled": 0});
    let mut defaults = defaults;
    defaults
        .as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    let (status, body) = f.owner().get(PATH).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"limits": defaults, "revision": "0"}));
    let (status, _) = f.viewer_read().get(PATH).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer does not read them");

    let mut changed = defaults.clone();
    changed["inputs_per_hour"] = json!(0);
    changed["digest_interval_ms"] = json!(60000);
    changed["event_wake_interval_ms"] = json!(0);
    changed["wake_task_context_max_bytes"] = json!(1024);
    changed["document_max_bytes"] = json!(32768);
    let put = json!({"limits": changed, "expected_revision": "0",
        "operation_id": Uuid::new_v4()});
    let (status, body) = f.viewer().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = f.owner().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let before = f.active().await;
    let (status, saved) = f.owner_write().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(f.active().await.1, before.1, "nothing is compiled");
    let (_, read) = f.owner().get(PATH).await;
    assert_eq!(
        read,
        json!({"limits": changed, "revision": saved["revision"]})
    );
    // What the supervisor code reads is what the route saved, without a restart.
    let (limits, revision) = settings::supervisor_limits(&f.pool).await.unwrap();
    assert_eq!(
        (limits.inputs_per_hour, limits.digest_interval_ms),
        (0, 60000)
    );
    assert_eq!(limits.event_wake_interval_ms, 0);
    assert_eq!(revision.to_string(), saved["revision"].as_str().unwrap());
    assert_eq!(limits.wake_task_context_max_bytes, 1024);
    assert_eq!(limits.document_max_bytes, 32768);
    // The other Settings values keep their revisions.
    let (_, own) = f.owner().get("/api/settings/profiles/limits").await;
    assert_eq!(own["revision"], "0");
    let (_, delivery) = f.owner().get("/api/settings/delivery-limits").await;
    assert_eq!(delivery["revision"], "0");

    // The same operation again answers as the first time; a stale read is a conflict.
    let (status, again) = f.owner_write().put(PATH, put.clone()).await;
    assert_eq!((status, &again), (StatusCode::OK, &saved));
    let stale = json!({"limits": defaults, "expected_revision": "0",
        "operation_id": Uuid::new_v4()});
    let (status, body) = f.owner_write().put(PATH, stale).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(f.owner().get(PATH).await.1, read);

    // Invalid limits are refused and store nothing.
    let expected = saved["revision"].clone();
    let mut cases = Vec::new();
    for field in defaults.as_object().unwrap().keys() {
        let mut huge = defaults.clone();
        huge[field] = json!(u64::MAX);
        cases.push(huge);
        let mut negative = defaults.clone();
        negative[field] = json!(-1);
        cases.push(negative);
    }
    let mut zero = defaults.clone();
    zero["inspect_actions"] = json!(0);
    cases.push(zero);
    let mut unknown = defaults.clone();
    unknown["surprise"] = json!(1);
    cases.push(unknown);
    for limits in cases {
        let put = json!({"limits": limits, "expected_revision": expected,
            "operation_id": Uuid::new_v4()});
        let (status, body) = f.owner_write().put(PATH, put).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{limits}: {body}");
    }
    assert_eq!(f.owner().get(PATH).await.1, read);
    let wrong = json!({"markdown": "x", "expected_revision": expected,
        "operation_id": Uuid::new_v4()});
    assert_eq!(
        f.owner_write().put(PATH, wrong).await.0,
        StatusCode::BAD_REQUEST
    );

    // A field the request leaves out keeps its stored value.
    let put = json!({"limits": {"inspect_actions": 7}, "expected_revision": expected,
        "operation_id": Uuid::new_v4()});
    let (status, body) = f.owner_write().put(PATH, put).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, now) = f.owner().get(PATH).await;
    assert_eq!(now["limits"]["inspect_actions"], 7);
    assert_eq!(now["limits"]["digest_interval_ms"], 60000);
    assert_eq!(now["limits"]["inputs_per_hour"], 0);
    assert_eq!(now["limits"]["event_wake_interval_ms"], 0);
    assert_eq!(now["limits"]["wake_task_context_max_bytes"], 1024);
    assert_eq!(now["limits"]["document_max_bytes"], 32768);
}

#[tokio::test]
async fn the_global_supervisor_document_is_saved_replayed_and_fenced_over_http() {
    const PATH: &str = "/api/settings/global-supervisor-document";
    let f = started().await;
    let (status, body) = f.owner().get(PATH).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"markdown": "", "revision": "0"}));
    let (status, _) = f.viewer_read().get(PATH).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer does not read it");

    let put = json!({"markdown": "Keep every project moving.",
        "expected_revision": "0", "operation_id": Uuid::new_v4()});
    let (status, body) = f.viewer().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = f.owner().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let before = f.active().await;
    let (status, saved) = f.owner_write().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(f.active().await.1, before.1, "it compiles nothing");
    let (_, read) = f.owner().get(PATH).await;
    assert_eq!(
        read,
        json!({"markdown": "Keep every project moving.", "revision": saved["revision"]})
    );
    // The project supervisor's document is a separate document.
    let (_, project) = f.owner().get("/api/settings/supervisor-document").await;
    assert_eq!(project, json!({"markdown": "", "revision": "0"}));
    let (markdown, revision) = settings::global_supervisor_document(&f.pool).await.unwrap();
    assert_eq!(
        (markdown.as_str(), revision.to_string()),
        (
            "Keep every project moving.",
            saved["revision"].as_str().unwrap().to_owned()
        )
    );

    let (status, again) = f.owner_write().put(PATH, put.clone()).await;
    assert_eq!((status, &again), (StatusCode::OK, &saved));
    let mut other = put.clone();
    other["markdown"] = json!("Something else.");
    assert_eq!(
        f.owner_write().put(PATH, other).await.0,
        StatusCode::CONFLICT
    );
    let stale =
        json!({"markdown": "Late.", "expected_revision": "0", "operation_id": Uuid::new_v4()});
    assert_eq!(
        f.owner_write().put(PATH, stale).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(f.owner().get(PATH).await.1, read);
    let limit = StoreLimits::default().documents.max_document_bytes;
    let big = json!({"markdown": "x".repeat(limit + 1), "expected_revision": saved["revision"],
        "operation_id": Uuid::new_v4()});
    assert_eq!(
        f.owner_write().put(PATH, big).await.0,
        StatusCode::BAD_REQUEST
    );
    let wrong = json!({"limits": {}, "expected_revision": saved["revision"],
        "operation_id": Uuid::new_v4()});
    assert_eq!(
        f.owner_write().put(PATH, wrong).await.0,
        StatusCode::BAD_REQUEST
    );
    let next = json!({"markdown": "", "expected_revision": saved["revision"],
        "operation_id": Uuid::new_v4()});
    let (status, body) = f.owner_write().put(PATH, next).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(f.owner().get(PATH).await.1["markdown"], "");
}

#[tokio::test]
async fn the_observation_limits_are_defaulted_validated_and_fenced_over_http() {
    const PATH: &str = "/api/settings/observation-limits";
    let f = started().await;
    // The defaults are the numbers that were constants before.
    let defaults = json!({
        "max_sources_per_node": 256, "max_events_per_node": 65536,
        "max_retained_bytes_per_node": 134217728, "max_calls_per_summary": 65536,
        "final_drain_grace_ms": 300000});
    let (status, body) = f.owner().get(PATH).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"limits": defaults, "revision": "0"}));
    let (status, _) = f.viewer_read().get(PATH).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer does not read them");

    let mut changed = defaults.clone();
    changed["max_sources_per_node"] = json!(1024);
    let put = json!({"limits": changed, "expected_revision": "0",
        "operation_id": Uuid::new_v4()});
    let (status, body) = f.viewer().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let before = f.active().await;
    let (status, saved) = f.owner_write().put(PATH, put.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(f.active().await.1, before.1, "nothing is compiled");
    let (_, read) = f.owner().get(PATH).await;
    assert_eq!(
        read,
        json!({"limits": changed, "revision": saved["revision"]})
    );
    // What a cap check reads on its own connection.
    let mut conn = f.pool.acquire().await.unwrap();
    let (limits, _) = settings::observation_limits(&mut conn).await.unwrap();
    assert_eq!(limits.max_sources_per_node, 1024);
    // The same operation again answers as the first time; a stale read is a
    // conflict; an invalid or unknown value is refused. Nothing changes.
    let (status, again) = f.owner_write().put(PATH, put).await;
    assert_eq!((status, &again), (StatusCode::OK, &saved));
    let stale = json!({"limits": defaults, "expected_revision": "0",
        "operation_id": Uuid::new_v4()});
    let (status, body) = f.owner_write().put(PATH, stale).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let mut cases = Vec::new();
    for field in defaults.as_object().unwrap().keys() {
        for bad in [json!(0), json!(u64::MAX), json!(-1)] {
            let mut limits = defaults.clone();
            limits[field] = bad;
            cases.push(limits);
        }
        let mut missing = defaults.clone();
        missing.as_object_mut().unwrap().remove(field);
        cases.push(missing);
    }
    let mut unknown = defaults.clone();
    unknown["surprise"] = json!(1);
    cases.push(unknown);
    for limits in cases {
        let put = json!({"limits": limits, "expected_revision": saved["revision"],
            "operation_id": Uuid::new_v4()});
        let (status, body) = f.owner_write().put(PATH, put).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{limits}: {body}");
    }
    assert_eq!(f.owner().get(PATH).await.1, read);
}

#[tokio::test]
async fn model_suggestions_are_read_from_the_discovery_cache_and_never_fail() {
    const PATH: &str = "/api/settings/model-suggestions";
    // No cache configured: nothing is suggested.
    let f = started().await;
    let (status, body) = f.owner().get(PATH).await;
    assert_eq!((status, &body), (StatusCode::OK, &json!({"harnesses": []})));
    let (status, _) = f.viewer_read().get(PATH).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("models.json");
    let root = format!(
        "intelligence_preferences_file={:?}",
        cache.to_str().unwrap()
    );
    let f = started_with(&root).await;
    // Configured but absent, and malformed: still an empty answer.
    for text in [None, Some("not json")] {
        if let Some(text) = text {
            std::fs::write(&cache, text).unwrap();
        }
        let (status, body) = f.owner().get(PATH).await;
        assert_eq!((status, &body), (StatusCode::OK, &json!({"harnesses": []})));
    }
    std::fs::write(
        &cache,
        json!([
            {"provider":"openai","model":"gpt-x","harness":"codex","source":"Codex CLI","observed_at":"2026-11-16T00:00:00Z"},
            {"provider":"anthropic","model":"claude-y","harness":"claude"},
        ])
        .to_string(),
    )
    .unwrap();
    let (status, body) = f.owner().get(PATH).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"harnesses": [
            {"harness":"claude","models":[{"provider":"anthropic","model":"claude-y","source":null,"observed_at":null}]},
            {"harness":"codex","models":[{"provider":"openai","model":"gpt-x","source":"Codex CLI","observed_at":"2026-11-16T00:00:00Z"}]},
        ]})
    );
    // A suggestion is not a gate: a level may name a model that is not listed.
    let level = "---\nid: standard-high\nname: Standard, high\ndescription: Ordinary work.\n---\n\
        ## Candidates\n| provider | model | reasoning | harnesses |\n|---|---|---|---|\n\
        | anthropic | a-model-nobody-suggested | high | claude |\n";
    f.save(Kind::Intelligence, "standard-high", level)
        .await
        .unwrap();
}

#[tokio::test]
async fn delivery_reporting_preferences_are_owner_only_revisioned_and_replayable() {
    let f = started().await;
    let project = Uuid::new_v4();
    let repository = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_execution_bindings
         (project_id,revision,binding,validated_at_ms,binding_observation)
         VALUES($1,1,$2,$3,'{}')",
    )
    .bind(project)
    .bind(json!({"repository_id": repository}))
    .bind(NOW)
    .execute(&f.pool)
    .await
    .unwrap();

    let path = format!("/api/settings/performance/delivery/{project}");
    let class = format!("{path}?work_class=maintenance");
    let initial = f.owner().get(&path).await;
    assert_eq!(initial.0, StatusCode::OK, "{}", initial.1);
    assert_eq!(initial.1["revision"], 0);
    assert_eq!(initial.1["effective_definition"]["kind"], "not_tracked");
    assert_eq!(f.viewer_read().get(&path).await.0, StatusCode::FORBIDDEN);

    let request = json!({"operation_id": Uuid::new_v4(), "expected_revision": 0,
        "definition": {"kind": "confirmed_completion"}});
    assert_eq!(
        f.owner().send("POST", &path, Some(request.clone())).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.viewer()
            .send("POST", &path, Some(request.clone()))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, saved) = f
        .owner_write()
        .send("POST", &path, Some(request.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["revision"], 1);
    assert_eq!(
        f.owner().get(&class).await.1["effective_definition"]["kind"],
        "confirmed_completion"
    );
    assert_eq!(
        f.owner_write().send("POST", &path, Some(request)).await,
        (StatusCode::OK, saved)
    );

    let merge = json!({"operation_id": Uuid::new_v4(), "expected_revision": 0, "work_class": "maintenance",
        "definition": {"kind": "target_branch_merge", "repository_id": repository, "target_ref": "refs/heads/main"}});
    let (status, body) = f
        .owner_write()
        .send("POST", &path, Some(merge.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revision"], 1);
    assert_eq!(
        f.owner().get(&class).await.1["effective_definition"]["kind"],
        "target_branch_merge"
    );
    let mut stale = merge;
    stale["operation_id"] = json!(Uuid::new_v4());
    assert_eq!(
        f.owner_write().send("POST", &path, Some(stale)).await.0,
        StatusCode::CONFLICT
    );
    let restore = json!({"operation_id": Uuid::new_v4(), "expected_revision": 1,
        "work_class": "maintenance", "definition": null});
    let (status, body) = f.owner_write().send("POST", &path, Some(restore)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["definition"], Value::Null);
    assert_eq!(body["revision"], 2);
    assert_eq!(body["effective_definition"]["kind"], "confirmed_completion");
    assert_eq!(f.owner().get(&class).await.1, body);
}

#[tokio::test]
async fn a_setting_refuses_a_misplaced_field_by_name_and_says_what_is_missing() {
    const PATH: &str = "/api/settings/source-retention-limits";
    let f = started().await;
    let limits = json!({"max_bundle_bytes": 1073741824u64, "max_staging_bytes": 73014444032u64});
    let operation = Uuid::new_v4();
    let refused = |body: Value| {
        let f = &f;
        async move {
            let (status, answer) = f.owner_write().put(PATH, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
            answer["message"].as_str().unwrap().to_owned()
        }
    };
    // `reason` belongs at the top of a command request, not in params.
    let message = refused(json!({"limits": limits, "expected_revision": "0",
        "operation_id": operation, "reason": "why"}))
    .await;
    assert!(
        message.contains("`reason`") && message.contains("top-level"),
        "{message}"
    );
    // The value of another setting, and a field no setting has.
    let message = refused(json!({"value": limits, "expected_revision": "0",
        "operation_id": operation}))
    .await;
    assert!(
        message.contains("`value`") && message.contains("`limits`"),
        "{message}"
    );
    let message = refused(
        json!({"markdown": "x", "limits": limits, "expected_revision": "0",
        "operation_id": operation}),
    )
    .await;
    assert!(
        message.contains("`markdown`") && message.contains("`limits`"),
        "{message}"
    );
    // Every missing field is named.
    let message = refused(json!({})).await;
    for field in ["`limits`", "`expected_revision`", "`operation_id`"] {
        assert!(message.contains(field), "{message}");
    }
    let message = refused(json!({"limits": limits, "operation_id": operation})).await;
    assert!(
        message.contains("`expected_revision`") && !message.contains("`limits`"),
        "{message}"
    );
    let message = refused(json!({"limits": limits, "expected_revision": "0"})).await;
    assert!(
        message.contains("`operation_id`") && message.contains("top level"),
        "{message}"
    );
    // A field of the wrong type, and a fault inside the value.
    let message = refused(json!({"limits": limits, "expected_revision": 0,
        "operation_id": operation}))
    .await;
    assert!(message.contains("`expected_revision`"), "{message}");
    let message = refused(json!({"limits": "many", "expected_revision": "0",
        "operation_id": operation}))
    .await;
    assert!(message.contains("`limits`"), "{message}");
    let message = refused(
        json!({"limits": {"max_bundle_bytes": "1", "max_staging_bytes": 2},
        "expected_revision": "0", "operation_id": operation}),
    )
    .await;
    assert!(
        message.contains("`limits`") && message.contains("invalid type"),
        "{message}"
    );
    let message = refused(
        json!({"limits": {"max_bundle_bytes": 1, "max_staging_bytes": 2,
        "extra": 3}, "expected_revision": "0", "operation_id": operation}),
    )
    .await;
    assert!(
        message.contains("`limits`") && message.contains("extra"),
        "{message}"
    );
    // A markdown setting names `markdown` the same way.
    let (status, answer) = f
        .owner_write()
        .put(
            "/api/settings/routing-document",
            json!({"markdown": 1, "expected_revision": "0", "operation_id": operation}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert!(
        answer["message"].as_str().unwrap().contains("`markdown`"),
        "{answer}"
    );
    // Nothing was applied.
    let (_, read) = f.owner().get(PATH).await;
    assert_eq!(read["revision"], "0");
}

#[tokio::test]
async fn a_setting_digest_names_its_stored_value_and_show_gives_the_revision_a_set_needs() {
    const PATH: &str = "/api/settings/source-retention-limits";
    let f = started().await;
    let set = |expected: &Value, staging: u64| {
        let f = &f;
        let body = json!({"limits": {"max_bundle_bytes": 1073741824u64, "max_staging_bytes": staging},
            "expected_revision": expected, "operation_id": Uuid::new_v4()});
        async move { f.owner_write().put(PATH, body).await }
    };
    // A group that was never set shows revision 0, which is what its first set expects.
    let (_, shown) = f.owner().get(PATH).await;
    assert_eq!(shown["revision"], "0");
    let (status, first) = set(&shown["revision"], 73014444032).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    // The set's revision is the store-wide one, so it is not 1: show now reports it.
    let (_, shown) = f.owner().get(PATH).await;
    assert_eq!(shown["revision"], first["revision"]);
    assert_ne!(first["revision"], "0");
    // A stale revision (the 0 that was shown before) is a conflict naming the current one.
    let (status, stale) = set(&json!("0"), 68719476736).await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    let current = first["revision"].as_str().unwrap();
    assert!(
        stale["message"].as_str().unwrap().contains(current),
        "{stale}"
    );
    let (_, unchanged) = f.owner().get(PATH).await;
    assert_eq!(unchanged, shown);
    // Another value is another digest; the first value again is the first digest.
    let (status, second) = set(&shown["revision"], 68719476736).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_ne!(second["digest"], first["digest"]);
    let (status, third) = set(&second["revision"], 73014444032).await;
    assert_eq!(status, StatusCode::OK, "{third}");
    assert_eq!(third["digest"], first["digest"]);
    assert_ne!(third["revision"], first["revision"]);
    // The digest is not the active snapshot's.
    assert_ne!(first["digest"], json!(f.active().await.1));
}
