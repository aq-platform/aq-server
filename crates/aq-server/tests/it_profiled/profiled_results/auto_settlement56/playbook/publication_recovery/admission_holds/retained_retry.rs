//! Task aaa2b304 (task 8dd41107, 2026-12-23): an attempt's good result was
//! held by a supervisor's queue hold, then `task.retry` released the attempt.
//! The result stayed retained, but no command could deliver or drop it:
//! `task.needs.set` was refused without detail and `task.delivery.release`
//! answered a generic conflict. A retained result that is no longer current
//! is reported and named by the refusals. Before a newer attempt exists, its
//! hold's release gives the claim back to its attempt and delivers it (owner
//! decision c871db7f, option A); otherwise it is settled once as not
//! deliverable. Its branch, pull request and retained source stay in custody.
use super::*;
use http_body_util::BodyExt;

async fn action(c: &Case, kind: &str, version: &str, payload: Value) -> (StatusCode, Value) {
    let id = Uuid::new_v4();
    let mut payload = payload;
    payload["operation_id"] = json!(id);
    payload["project_id"] = json!(c.id.project_id);
    payload["expected_version"] = json!(version);
    let request = json!({"operation_id":id,"kind":kind,
        "subject":{"type":"task","id":c.id.task_id,"revision":version},
        "expected_versions":{"task":version},"payload":payload});
    let response = aq_server::build_admin_router(c.env.f.state.clone())
        .oneshot(
            Request::post("/api/v1/actions")
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(Body::from(request.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

/// The task's live Graph version, as the owner's task read reports it.
async fn version(c: &Case) -> String {
    let scope = json!({"project_id":c.id.project_id,"task_id":c.id.task_id});
    let work = apply(c, "task.work", scope).await;
    let version = work["data"]["task"]["version"]
        .as_u64()
        .or_else(|| work["data"]["version"].as_u64())
        .unwrap_or(c.env.expected_version);
    version.to_string()
}

/// The predecessor's pinned source export, which a replacement needs.
async fn seed_pinned_export(c: &Case) {
    let linked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_launch_source_exports WHERE attempt_id=$1)",
    )
    .bind(c.id.attempt_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    if linked {
        return;
    }
    let export = Uuid::new_v4();
    let mut tx = c.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_source_exports(operation_id,project_id,request_bytes,request_digest,reserved_bytes,charged_bytes,state)
         SELECT $1,project_id,v,encode(sha256(v),'hex'),1048577,1048577,'pending'
         FROM project_execution_bindings, LATERAL (SELECT convert_to(jsonb_build_object('project_revision',revision)::text,'UTF8') v) pinned
         WHERE project_id=$2").bind(export).bind(c.id.project_id).execute(&mut *tx).await.unwrap();
    sqlx::query(
        "INSERT INTO profiled_launch_source_exports(attempt_id,operation_id) VALUES($1,$2)",
    )
    .bind(c.id.attempt_id)
    .bind(export)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// A held, green, published result whose queue hold names it, after the
/// owner's `task.retry` released its attempt. Returns the queue hold and the
/// delivery run.
async fn retried() -> (Case, Host, Value, String) {
    let c = Box::pin(Case::new()).await;
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    c.forge.green_queue.store(true, Ordering::SeqCst);
    *c.forge.branch.lock().unwrap() = Some(None);
    let host = Host::new(&c).await;
    let run = host.announce(c.id.report_id).await;
    host.publish_and_check(&c, &run, &c.id.head).await;
    let queue = hold(
        c.id.project_id,
        c.id.task_id,
        "queue",
        "review the exact published head",
    );
    apply(&c, "task.delivery.hold", queue).await;
    let scope = json!({"project_id":c.id.project_id,"task_id":c.id.task_id});
    let show = apply(&c, "task.delivery.show", scope).await;
    let mut hold = show["holds"][0].clone();
    // `release` names the hold by the operation that recorded it.
    hold["operation_id"] = hold["hold_id"].clone();
    assert_eq!(hold["mode"], "queue");
    assert_eq!(hold["activation"]["result_id"], json!(c.id.report_id));
    assert_eq!(hold["active"], true);
    assert!(hold.get("retained_result").is_none(), "{hold}");
    // Delivery holds the result on a merge conflict, so the owner's retry
    // releases it for a worker repair instead of rerunning delivery.
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','policy',$3)")
        .bind(c.id.report_id).bind(c.id.task_id).bind(NOW as i64).execute(&c.pool).await.unwrap();
    let conflict = Uuid::new_v4();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms) VALUES($1,$2,1,$3,'pull_request.merge',$4,0,$5,'conflict','{}'::jsonb,$6,$6)")
        .bind(conflict).bind(c.ns).bind(conflict.to_string()).bind(c.id.task_id.to_string())
        .bind(json!({"project":c.id.project_id,"result_ready":{"task_id":c.id.task_id,"project_id":c.id.project_id,
            "attempt_id":c.id.attempt_id,"result_id":c.id.report_id},"expected_head_sha":c.id.head}))
        .bind(NOW as i64).execute(&c.pool).await.unwrap();
    seed_pinned_export(&c).await;
    crate::profiled_results::auto_settlement56::replacement::seed_native_offer_clock(
        &c.pool,
        c.id.attempt_id,
    )
    .await;
    let current = version(&c).await;
    let reason = json!({});
    let (status, retry) = action(&c, "task.retry", &current, reason.clone()).await;
    let retry = if retry["data"]["disposition"] == "conflict" {
        let live = retry["data"]["current_versions"]["task"]
            .as_str()
            .unwrap()
            .to_owned();
        action(&c, "task.retry", &live, reason).await.1
    } else {
        assert!(status.is_success(), "{retry}");
        retry
    };
    assert_eq!(retry["data"]["disposition"], "confirmed", "{retry}");
    assert!(!c.env.holds_task().await, "task.retry released the attempt");
    (c, host, hold, run)
}

fn settle(c: &Case, hold: &Value, result: Uuid) -> Value {
    json!({"project_id":c.id.project_id,"task_id":c.id.task_id,"operation_id":Uuid::new_v4(),
        "hold_id":hold["hold_id"],"result_id":result,
        "evidence":"The retry replaces this result; its PR stays open for review"})
}

/// The result's branch, pull request and retained source are untouched.
async fn assert_custody(c: &Case) {
    let (state, pushed, grant): (String, bool, bool) = sqlx::query_as(
        "SELECT p.state,
           EXISTS(SELECT 1 FROM delivery_pushed_results WHERE report_id=$2 AND head=$3),
           EXISTS(SELECT 1 FROM delivery_git_grants WHERE attempt_id=$4)
         FROM delivery_pull_requests p WHERE p.task_id=$1",
    )
    .bind(c.id.task_id)
    .bind(c.id.report_id)
    .bind(&c.id.head)
    .bind(c.id.attempt_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!((state.as_str(), pushed, grant), ("open", true, true));
    assert!(c.forge.dequeues.lock().unwrap().is_empty());
    assert_eq!(c.pushes().len(), 1, "no further push");
    assert_no_enqueue(c).await;
}

#[tokio::test]
async fn a_retained_result_after_retry_is_named_and_settled_as_not_deliverable() {
    let (c, host, hold, _run) = Box::pin(retried()).await;
    let scope = json!({"project_id":c.id.project_id,"task_id":c.id.task_id});

    // The successor's needs are refused with the hold and result named.
    #[cfg(feature = "project_environments")]
    {
        let live = version(&c).await;
        let (status, refused) = action(
            &c,
            "task.needs.set",
            &live,
            json!({"needs":[],"use_workspace_defaults":false}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["code"], "needs_blocked_by_retained_delivery");
        let message = refused["message"].as_str().unwrap();
        for named in [
            hold["hold_id"].as_str().unwrap(),
            &c.id.report_id.to_string(),
            &c.id.attempt_id.to_string(),
        ] {
            assert!(message.contains(named), "{message}");
        }
    }

    // The holds report the retained, no longer current result.
    let show = apply(&c, "task.delivery.show", scope.clone()).await;
    let held = &show["holds"][0];
    assert_eq!(held["current_revision"]["result_id"], Value::Null);
    let retained = &held["retained_result"];
    assert_eq!(retained["result_id"], json!(c.id.report_id), "{held}");
    assert_eq!(retained["attempt_id"], json!(c.id.attempt_id));
    assert_eq!(retained["state"], "released");
    assert_eq!(retained["settlement"], Value::Null);
    let work = apply(&c, "task.work", scope.clone()).await;
    assert_eq!(work["data"]["delivery_holds"], show["holds"]);
    let schema: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/human-graph/v1/schema.json"
    )))
    .unwrap();
    // The added field follows its published schema. (A hold whose activation
    // names a published head is not checked whole here.)
    let retained_schema = json!({"$ref":"#/components/schemas/HumanDeliveryHoldRetained"});
    let schema_valid = |holds: &Value| {
        holds
            .as_array()
            .unwrap()
            .iter()
            .all(|h| aq_agent_api::check(&schema, &retained_schema, &h["retained_result"]))
    };
    assert!(schema_valid(&show["holds"]), "schema: {show}");

    // The current revision and an unknown result cannot be settled.
    let other = settle(&c, &hold, Uuid::new_v4());
    let (status, refused) = command(&c.env.f.state, "task.delivery.settle", other).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"], "delivery_result_not_retained");

    // One settlement, idempotent by operation ID.
    let request = settle(&c, &hold, c.id.report_id);
    let saved = apply(&c, "task.delivery.settle", request.clone()).await;
    assert_eq!(saved["result_id"], json!(c.id.report_id));
    assert_eq!(saved["attempt_id"], json!(c.id.attempt_id));
    assert_eq!(saved["hold_id"], hold["hold_id"]);
    assert_eq!(saved["actor"], json!({"kind":"owner","id":c.env.f.actor}));
    assert_eq!(saved["evidence"], request["evidence"]);
    assert_eq!(
        apply(&c, "task.delivery.settle", request.clone()).await,
        saved
    );
    let mut changed = request;
    changed["evidence"] = json!("A different attestation");
    assert_eq!(
        command(&c.env.f.state, "task.delivery.settle", changed)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let again = settle(&c, &hold, c.id.report_id);
    let (status, refused) = command(&c.env.f.state, "task.delivery.settle", again).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"], "delivery_result_already_settled");

    let show = apply(&c, "task.delivery.show", scope).await;
    let retained = &show["holds"][0]["retained_result"];
    assert_eq!(retained["state"], "settled_not_deliverable");
    assert_eq!(retained["settlement"], saved);
    assert!(schema_valid(&show["holds"]), "schema: {show}");

    // A settled result is not approved for delivery any more.
    let approval = release(&c, &hold, c.id.report_id, Some(&c.id.head));
    let (status, refused) = command(&c.env.f.state, "task.delivery.release", approval).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(
        refused["error"], "delivery_result_already_settled",
        "{refused}"
    );
    assert!(
        !c.env.holds_task().await,
        "the refused release changed no claim"
    );

    // Nothing was published, enqueued, closed or dropped.
    poll_again(&c);
    host.pass().await;
    assert_custody(&c).await;
}

#[tokio::test]
async fn a_retained_result_is_superseded_once_a_newer_attempt_starts() {
    let (c, _host, hold, _run) = Box::pin(retried()).await;
    // A newer attempt of the task, granted after the release.
    let newer = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO execution_attempts SELECT (jsonb_populate_record(NULL::execution_attempts, to_jsonb(a)
           || jsonb_build_object('attempt_id',$2::uuid,'offer_id',gen_random_uuid(),'session_id',gen_random_uuid(),
             'holds_task',true,'kind','legacy_fixture','state',$3::jsonb))).*
         FROM execution_attempts a WHERE a.attempt_id=$1",
    )
    .bind(c.id.attempt_id)
    .bind(newer)
    .bind(json!({"status":"granted","grant":{"lease":"fixture"},
        "offer":{"binding":{"assignment_generation":1_000_000}}}))
    .execute(&c.pool)
    .await
    .unwrap();

    let scope = json!({"project_id":c.id.project_id,"task_id":c.id.task_id});
    let show = apply(&c, "task.delivery.show", scope).await;
    let retained = &show["holds"][0]["retained_result"];
    assert_eq!(retained["state"], "superseded", "{show}");
    assert_eq!(retained["successor_attempt_id"], json!(newer));

    let approval = release(&c, &hold, c.id.report_id, Some(&c.id.head));
    let (status, refused) = command(&c.env.f.state, "task.delivery.release", approval).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"], "delivery_result_superseded", "{refused}");
    assert_no_enqueue(&c).await;

    // It can still be settled; custody is kept.
    let saved = apply(
        &c,
        "task.delivery.settle",
        settle(&c, &hold, c.id.report_id),
    )
    .await;
    assert_eq!(saved["result_id"], json!(c.id.report_id));
    assert_custody(&c).await;
}

/// Owner decision c871db7f (option A): before a newer attempt exists, the
/// hold's release of the retained result gives the task claim back to its
/// released attempt and approves it, so delivery enqueues the exact PR head.
#[tokio::test]
async fn a_released_retained_result_is_reclaimed_and_enqueued_through_its_hold() {
    use aq_server::profiled_execution::replacement::{self, Assessment};
    let (c, host, hold, run) = Box::pin(retried()).await;
    let scope = json!({"project_id":c.id.project_id,"task_id":c.id.task_id});

    // A hold that did not name the result cannot approve it.
    let later = super::hold(c.id.project_id, c.id.task_id, "queue", "after the retry");
    let recorded = apply(&c, "task.delivery.hold", later.clone()).await;
    assert_eq!(recorded["activation"]["result_id"], Value::Null);
    let other = release(&c, &later, c.id.report_id, Some(&c.id.head));
    let (status, refused) = command(&c.env.f.state, "task.delivery.release", other).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"], "delivery_result_not_held", "{refused}");
    // That hold also keeps the queue closed until it is withdrawn.
    let withdrawal = json!({"project_id":c.id.project_id,"task_id":c.id.task_id,
        "operation_id":Uuid::new_v4(),"hold_id":later["operation_id"],
        "reason":"Recorded after the retry; it does not review this result"});
    apply(&c, "task.delivery.withdraw", withdrawal).await;
    let withdrawn = release(&c, &later, c.id.report_id, Some(&c.id.head));
    let (status, refused) = command(&c.env.f.state, "task.delivery.release", withdrawn).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"], "delivery_result_not_held", "{refused}");
    // A stale head is refused, and the claim is not reclaimed by a refusal.
    let stale = release(&c, &hold, c.id.report_id, Some(&"5".repeat(40)));
    let (status, refused) = command(&c.env.f.state, "task.delivery.release", stale).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(!c.env.holds_task().await);

    let approval = release(&c, &hold, c.id.report_id, Some(&c.id.head));
    let saved = apply(&c, "task.delivery.release", approval.clone()).await;
    assert_eq!(saved["result_id"], json!(c.id.report_id));
    assert_eq!(saved["published_head"], json!(c.id.head));
    let reclaimed = &saved["custody_reclaimed"];
    assert_eq!(reclaimed["attempt_id"], json!(c.id.attempt_id), "{saved}");
    assert_eq!(reclaimed["result_id"], json!(c.id.report_id));
    assert_eq!(reclaimed["hold_id"], hold["hold_id"]);
    assert_eq!(reclaimed["operation_id"], approval["operation_id"]);
    assert!(c.env.holds_task().await, "the release reclaimed the claim");
    // Idempotent by operation ID; a changed replay is refused.
    assert_eq!(
        apply(&c, "task.delivery.release", approval.clone()).await,
        saved
    );
    let mut changed = approval;
    changed["evidence"] = json!("A different attestation");
    let (status, _) = command(&c.env.f.state, "task.delivery.release", changed).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // The result is current again, and the hold reports the reclaim.
    let show = apply(&c, "task.delivery.show", scope).await;
    let held = show["holds"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["hold_id"] == hold["hold_id"])
        .unwrap();
    assert_eq!(held["current_revision"]["result_id"], json!(c.id.report_id));
    assert!(held.get("retained_result").is_none(), "{held}");
    assert_eq!(&held["custody_reclaimed"], reclaimed);
    let schema: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/human-graph/v1/schema.json"
    )))
    .unwrap();
    let reclaim_schema = json!({"$ref":"#/components/schemas/HumanDeliveryHoldReclaim"});
    assert!(aq_agent_api::check(&schema, &reclaim_schema, reclaimed));
    // The settlement of a current result is refused.
    let (status, refused) = command(
        &c.env.f.state,
        "task.delivery.settle",
        settle(&c, &hold, c.id.report_id),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"], "delivery_result_current");

    // The scheduler does not release the attempt again for the old retry.
    let state = &c.env.f.state;
    if let Assessment::Replace(r) = replacement::assess_task(state, c.id.task_id, NOW + 1)
        .await
        .unwrap()
    {
        let _ = replacement::release(state, c.id.task_id, &r).await;
    }
    assert!(
        c.env.holds_task().await,
        "the claim stays with the reclaimed attempt"
    );

    // Delivery enqueues the exact approved head.
    let merge = host.intent(
        &c,
        &run,
        "pull_request.merge",
        json!({"method":"merge","expected_head_sha":c.id.head}),
    );
    host.accept(&merge).await;
    poll_again(&c);
    host.pass().await;
    assert_eq!(
        c.forge.enqueues.lock().unwrap().as_slice(),
        std::slice::from_ref(&c.id.head)
    );
}

/// An offer made after the retry holds the task, so the released attempt
/// cannot take its claim back; nothing changes.
#[tokio::test]
async fn a_retained_result_is_not_reclaimed_while_a_successor_offer_holds_the_task() {
    let (c, _host, hold, _run) = Box::pin(retried()).await;
    let offered = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO execution_attempts SELECT (jsonb_populate_record(NULL::execution_attempts, to_jsonb(a)
           || jsonb_build_object('attempt_id',$2::uuid,'offer_id',gen_random_uuid(),'session_id',gen_random_uuid(),
             'holds_task',true,'kind','legacy_fixture','state',$3::jsonb))).*
         FROM execution_attempts a WHERE a.attempt_id=$1",
    )
    .bind(c.id.attempt_id)
    .bind(offered)
    .bind(json!({"status":"offered","grant":null,
        "offer":{"binding":{"assignment_generation":1_000_000}}}))
    .execute(&c.pool)
    .await
    .unwrap();
    let scope = json!({"project_id":c.id.project_id,"task_id":c.id.task_id});
    let show = apply(&c, "task.delivery.show", scope).await;
    let retained = &show["holds"][0]["retained_result"];
    assert_eq!(retained["state"], "released", "{show}");
    assert_eq!(retained["successor_attempt_id"], json!(offered));

    let approval = release(&c, &hold, c.id.report_id, Some(&c.id.head));
    let (status, refused) = command(&c.env.f.state, "task.delivery.release", approval).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(
        refused["error"], "delivery_result_successor_offered",
        "{refused}"
    );
    assert!(
        refused["message"]
            .as_str()
            .unwrap_or_default()
            .contains(&offered.to_string()),
        "{refused}"
    );
    assert!(!c.env.holds_task().await);
    let reclaims: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_admission_reclaims")
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert_eq!(reclaims, 0);
    assert_custody(&c).await;
}
