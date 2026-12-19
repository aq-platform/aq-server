use super::*;
use aq_delivery::external_merge::{self, Fit, Merged};
use aq_playbook_domain::delivery_store::external_replays::schedule;

async fn record(c: &Case, fit: Fit) -> (Uuid, Value) {
    let onboarding = json!({"binding_generation":c.id.binding_generation,
        "request":{"github":c.target.github},"default_branch":c.target.default_branch});
    sqlx::query("INSERT INTO repository_onboardings(operation_id,actor_id,request_digest,project_id,
        repository_id,step,state,created_at_ms,updated_at_ms) VALUES($1,$2,repeat('b',64),$3,$4,'bound',$5,$6,$6)")
        .bind(Uuid::new_v4()).bind(c.env.f.actor).bind(c.id.project_id).bind(c.id.repository_id)
        .bind(onboarding).bind(NOW as i64).execute(&c.pool).await.unwrap();
    let operation = Uuid::new_v4();
    let merged = Merged {
        pull_request: 1,
        pull_request_head: c.id.head.clone(),
        merge_sha: "6".repeat(40),
        url: "https://example.invalid/1".into(),
        base_branch: c.target.default_branch.clone(),
        required_checks: vec!["tests".into()],
        fit,
        patches: None,
    };
    let mut tx = c.pool.begin().await.unwrap();
    external_merge::record(
        &mut tx,
        (&c.target, &c.id),
        (operation, c.env.f.actor),
        &merged,
        NOW as i64,
    )
    .await
    .unwrap();
    let replay = schedule(&mut tx, operation, NOW as i64).await.unwrap();
    tx.commit().await.unwrap();
    (operation, replay)
}

// This host fixture supplies intents directly. Model only the public engine
// projection and its retention transition, with no engine writer.
async fn engine(c: &Case, status: &str) {
    sqlx::raw_sql(
        "UPDATE playbook_outbox SET fanout_complete=true WHERE status='engine_accepted';
        CREATE SCHEMA aq_playbooks;
        CREATE TABLE aq_playbooks.inspection_rows(
            namespace text, kind text, item_key text, run_id text, public_value jsonb);
        CREATE TABLE aq_playbooks.run_history(
            namespace text, kind text, run_id text, root_id text);",
    )
    .execute(&c.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO aq_playbooks.inspection_rows
        SELECT 'aq/'||namespace_id::text||'/'||generation::text, 'runs', run_id, run_id,
            jsonb_build_object('id',run_id,'root',run_id,'parent',null,'children','[]'::jsonb,
                  'status',$1::text,'pending',null,'outcome',null) FROM playbook_effects WHERE command_name='pull_request.merge'
        UNION ALL
        SELECT 'aq/'||namespace_id::text||'/'||generation::text, 'effects', intent_id, run_id,
            jsonb_build_object('id',intent_id,'run',run_id,'handle',operation_id,'command',command_name,
                'status','unknown','cancel_requested',false,'cancel_dispatched',false)
        FROM playbook_effects WHERE command_name='pull_request.merge'")
        .bind(status).execute(&c.pool).await.unwrap();
}

async fn show(c: &Case) -> Value {
    let scope = json!({"project_id":c.id.project_id,"task_id":c.id.task_id});
    apply(c, "task.delivery.show", scope).await["holds"][0].clone()
}

async fn unchanged(c: &Case, receipt: Uuid) {
    let untouched: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM delivery_external_merge_replays q
            JOIN delivery_external_merges x USING(operation_id)
            WHERE q.operation_id=$1 AND q.event_id IS NULL AND x.report_id=$2)
            AND NOT EXISTS (SELECT 1 FROM delivery_admission_releases WHERE result_id=$2)
            AND NOT EXISTS (SELECT 1 FROM delivery_approved_merge_dispatches WHERE result_id=$2)
            AND NOT EXISTS (SELECT 1 FROM delivery_decisions WHERE result_id=$2)
            AND NOT EXISTS (SELECT 1 FROM profiled_auto_settlements WHERE report_id=$2 AND disposition<>'held')
            AND EXISTS (SELECT 1 FROM profiled_result_heads WHERE report_id=$2 AND attempt_id=$3)")
        .bind(receipt).bind(c.id.report_id).bind(c.id.attempt_id).fetch_one(&c.pool).await.unwrap();
    assert!(untouched && c.env.holds_task().await);
    assert_no_enqueue(c).await;
    assert_eq!(c.forge.merge_reads.load(Ordering::SeqCst), 0);
    assert_eq!(c.pushes().len(), 1);
}

#[tokio::test]
async fn exact_receipt_ends_only_the_finishing_wait_and_replay_requires_owner_review() {
    let (c, host) = Box::pin(held_merge()).await;
    // The old installation run predates project-specific operation markers.
    sqlx::query(
        "UPDATE playbook_host_operations SET request=request - '_aq_project_id'
                 WHERE command_name='pull_request.merge' AND status='running'",
    )
    .execute(&c.pool)
    .await
    .unwrap();
    let initial = show(&c).await;
    let (receipt, replay) = record(&c, Fit::Exact).await;
    assert_eq!(replay["state"], "held");
    let mut conn = c.pool.acquire().await.unwrap();
    assert!(
        publication::in_flight(&mut conn, c.id.report_id, None)
            .await
            .unwrap()
    );
    drop(conn);
    poll_again(&c);
    assert_eq!(host.pass().await, 0, "no engine projection");
    engine(&c, "running").await;
    poll_again(&c);
    assert_eq!(host.pass().await, 0, "still able to dispatch work");
    sqlx::query("UPDATE aq_playbooks.inspection_rows SET public_value=public_value || '{\"status\":\"finishing\"}' WHERE kind='runs'")
        .execute(&c.pool).await.unwrap();

    for (field, value) in [
        ("children", json!(["other-run"])),
        ("parent", json!("other-run")),
        ("pending", json!("another-handler")),
        ("outcome", json!("delivered")),
    ] {
        let change = "UPDATE aq_playbooks.inspection_rows SET public_value=public_value ||
            jsonb_build_object($1::text, $2::jsonb) WHERE kind='runs'";
        sqlx::query(change)
            .bind(field)
            .bind(value)
            .execute(&c.pool)
            .await
            .unwrap();
        poll_again(&c);
        assert_eq!(host.pass().await, 0, "{field}");
        let restore = if field == "children" {
            json!([])
        } else {
            Value::Null
        };
        sqlx::query(change)
            .bind(field)
            .bind(restore)
            .execute(&c.pool)
            .await
            .unwrap();
    }
    for cancelled in [true, false] {
        sqlx::query("UPDATE aq_playbooks.inspection_rows
                     SET public_value=public_value || jsonb_build_object('cancel_requested',$1::boolean)
                     WHERE kind='effects'")
            .bind(cancelled).execute(&c.pool).await.unwrap();
        if cancelled {
            poll_again(&c);
            assert_eq!(host.pass().await, 0, "cancellation is pending");
        }
    }

    let (operation, request): (Uuid, Value) = sqlx::query_as(
        "SELECT operation_id,request FROM playbook_host_operations WHERE command_name='pull_request.merge'")
        .fetch_one(&c.pool).await.unwrap();
    for (key, value) in [
        ("delivery_admission_started", json!(1)),
        ("queue_enqueue", json!({})),
        ("expected_head_sha", json!("8".repeat(40))),
        ("merge_target", json!({})),
        ("pull_request", json!(2)),
    ] {
        let mut changed = request.clone();
        changed[key] = value;
        sqlx::query("UPDATE playbook_host_operations SET request=$2 WHERE operation_id=$1")
            .bind(operation)
            .bind(changed)
            .execute(&c.pool)
            .await
            .unwrap();
        poll_again(&c);
        assert_eq!(host.pass().await, 0, "{key}");
    }
    sqlx::query("UPDATE playbook_host_operations SET request=$2 WHERE operation_id=$1")
        .bind(operation)
        .bind(&request)
        .execute(&c.pool)
        .await
        .unwrap();
    let driver = aq_playbook_domain::delivery_runs::DeliveryRuns {
        pool: &c.pool,
        namespace: &host.namespace,
        installation_routing: false,
        results: &aq_playbook_domain::delivery_store::PgDelivery(c.pool.clone()),
        operations: host.ops.as_ref(),
    };
    // Crash after the marker commits. No authority, dispatch or replay changes.
    let answer = driver
        .dispatch(operation, "pull_request.merge", &request, || {
            Ok((c.env.f.state.clock)().timestamp_millis())
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.diagnostic, Some("obsolete_merge_wait"));
    assert_eq!(answer.outcome, "not_mergeable");
    assert!(answer.detail.unwrap().contains("merged externally"));
    unchanged(&c, receipt).await;
    assert!(show(&c).await["current_revision"]["pull_request"].is_null());
    poll_again(&c);
    assert_eq!(host.pass().await, 1);
    assert_eq!(host.pass().await, 0);
    let status: String =
        sqlx::query_scalar("SELECT status FROM playbook_host_operations WHERE operation_id=$1")
            .bind(operation)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(status, "not_mergeable");
    let completions = host
        .service
        .outbox(&host.runtime, 0, 32)
        .await
        .unwrap()
        .into_iter()
        .filter(|(_, _, event)| event.correlation.get("operation") == Some(&operation.to_string()))
        .map(|(_, _, event)| event.payload)
        .collect::<Vec<_>>();
    assert_eq!(
        completions,
        [json!({"outcome":"not_mergeable","output":{}})]
    );

    // Once the root enters history the old run no longer gates replay.
    sqlx::raw_sql("INSERT INTO aq_playbooks.run_history
             SELECT namespace,kind,run_id,run_id FROM aq_playbooks.inspection_rows WHERE kind='runs';
             DELETE FROM aq_playbooks.inspection_rows;")
        .execute(&c.pool).await.unwrap();
    let current = show(&c).await;
    assert_eq!(current, initial);
    assert_eq!(current["active"], true);
    assert_eq!(current["current_revision"]["published_head"], c.id.head);
    assert_eq!(
        host.service
            .collect_result_ready(&host.runtime, 8)
            .await
            .unwrap(),
        0
    );
    let key = json!({"operation_id":current["hold_id"]});
    let wrong = release(&c, &key, c.id.report_id, Some(&"5".repeat(40)));
    assert_eq!(
        command(&c.env.f.state, "task.delivery.release", wrong)
            .await
            .0,
        StatusCode::CONFLICT
    );
    unchanged(&c, receipt).await;
    let approved = release(&c, &key, c.id.report_id, Some(&c.id.head));
    // A hold activated at another revision can still be released against the
    // exact receipt (task 44e974bc, tested below). A receipt that no longer
    // holds cannot.
    for (change, restore, original) in [
        (
            "UPDATE repository_onboardings SET state=state || jsonb_build_object('binding_generation',42)",
            "UPDATE repository_onboardings SET state=state || jsonb_build_object('binding_generation',$1::jsonb)",
            json!(c.id.binding_generation),
        ),
        (
            "UPDATE delivery_pull_requests SET state='open'",
            "UPDATE delivery_pull_requests SET state=$1::jsonb #>> '{}'",
            json!("merged"),
        ),
    ] {
        sqlx::query(change).execute(&c.pool).await.unwrap();
        assert!(
            show(&c).await["current_revision"]["published_head"].is_null(),
            "{change}"
        );
        assert_eq!(
            command(&c.env.f.state, "task.delivery.release", approved.clone())
                .await
                .0,
            StatusCode::CONFLICT,
            "{change}"
        );
        sqlx::query(restore)
            .bind(original)
            .execute(&c.pool)
            .await
            .unwrap();
    }
    let saved = apply(&c, "task.delivery.release", approved.clone()).await;
    assert_eq!(saved["actor"]["kind"], "owner");
    assert_eq!(apply(&c, "task.delivery.release", approved).await, saved);
    assert_eq!(show(&c).await["active"], false);

    let run = host.announce(c.id.report_id).await;
    let merge = host.intent(
        &c,
        &run,
        "pull_request.merge",
        json!({"method":"merge","expected_head_sha":c.id.head}),
    );
    host.accept(&merge).await;
    assert_eq!(host.pass().await, 1);
    let status: String = sqlx::query_scalar(
        "SELECT status FROM playbook_host_operations
        WHERE command_name='pull_request.merge' AND request->>'external_merge_replay'=$1",
    )
    .bind(receipt.to_string())
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(status, "merged");
    assert_eq!(
        host.service
            .collect_result_ready(&host.runtime, 8)
            .await
            .unwrap(),
        0
    );
    assert!(c.env.holds_task().await);
    assert_no_enqueue(&c).await;
    assert_eq!(c.pushes().len(), 1);
    assert_eq!(c.forge.merge_reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn queue_release_survives_verified_merged_delivery_replay() {
    let c = Box::pin(Case::new()).await;
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    c.forge.green_queue.store(true, Ordering::SeqCst);
    *c.forge.branch.lock().unwrap() = Some(None);
    let scope = json!({"project_id":c.id.project_id,"task_id":c.id.task_id});
    let queue = hold(c.id.project_id, c.id.task_id, "queue", "verify checks");
    let activation = apply(&c, "task.delivery.hold", queue.clone()).await;
    assert!(activation["activation"]["pull_request"].is_null());
    let host = Host::new(&c).await;
    let run = host.announce(c.id.report_id).await;
    host.publish_and_check(&c, &run, &c.id.head).await;
    let merge = host.intent(
        &c,
        &run,
        "pull_request.merge",
        json!({"method":"merge","expected_head_sha":c.id.head}),
    );
    let waiting: Uuid = serde_json::from_value(host.accept(&merge).await).unwrap();
    assert_eq!(host.pass().await, 0);
    let approved = release(&c, &queue, c.id.report_id, Some(&c.id.head));
    let saved = apply(&c, "task.delivery.release", approved.clone()).await;
    let released = show(&c).await;
    assert_eq!(released["active"], false);
    assert_eq!(released["release"], saved);

    let (operation, _) = record(&c, Fit::Exact).await;
    let params = json!({"project_id":c.id.project_id,"report_id":c.id.report_id,
        "revision":c.id.revision,"repository_id":c.id.repository_id,"operation_id":operation,
        "attempt_id":c.id.attempt_id,"assignment_generation":c.env.report.binding.assignment_generation,
        "pull_request":1});
    let replay = apply(&c, "result.delivery.merged", params.clone()).await;
    assert_eq!(replay["receipt"]["operation_id"], json!(operation));
    assert_eq!(replay["replay"]["state"], "queued");
    assert_eq!(show(&c).await, released);
    let work = apply(&c, "task.work", scope).await;
    assert_eq!(work["data"]["delivery_holds"], json!([released]));
    assert_eq!(apply(&c, "task.delivery.release", approved).await, saved);

    // The old run is retained in history while its host row still says running.
    engine(&c, "finishing").await;
    sqlx::raw_sql("INSERT INTO aq_playbooks.run_history
             SELECT namespace,kind,run_id,run_id FROM aq_playbooks.inspection_rows WHERE kind='runs';
             DELETE FROM aq_playbooks.inspection_rows;")
        .execute(&c.pool).await.unwrap();
    let run = host.announce(c.id.report_id).await;
    let merge = host.intent(&c, &run, "pull_request.merge", merge.input);
    let replayed: Uuid = serde_json::from_value(host.accept(&merge).await).unwrap();
    assert_eq!(host.pass().await, 1);
    for (operation, expected) in [(waiting, "running"), (replayed, "merged")] {
        let status: String =
            sqlx::query_scalar("SELECT status FROM playbook_host_operations WHERE operation_id=$1")
                .bind(operation)
                .fetch_one(&c.pool)
                .await
                .unwrap();
        assert_eq!(status, expected);
    }
    assert_eq!(show(&c).await, released);
    let repeated = apply(&c, "result.delivery.merged", params).await;
    assert_eq!(repeated["receipt"], replay["receipt"]);
    assert_eq!(repeated["replay"]["state"], "announced");
    assert_no_enqueue(&c).await;
    assert_eq!(c.pushes().len(), 1);
    assert!(c.env.holds_task().await);

    let mut conn = c.pool.acquire().await.unwrap();
    assert_eq!(
        publication::in_flight_operation(&mut conn, c.id.report_id, None)
            .await
            .unwrap(),
        None
    );
    sqlx::query("UPDATE playbook_host_operations SET request=request || jsonb_build_object(
        'pull_request_head',repeat('5',40),'delivery_admission_started',$2::bigint) WHERE operation_id=$1")
        .bind(waiting).bind(NOW as i64).execute(&mut *conn).await.unwrap();
    assert_eq!(
        publication::in_flight_operation(&mut conn, c.id.report_id, None)
            .await
            .unwrap(),
        Some(waiting),
        "a possible dispatch for a different PR head still owns the fence"
    );
}

#[tokio::test]
async fn an_alternate_branch_receipt_even_with_the_same_head_cannot_retire_the_wait() {
    let (c, host) = Box::pin(held_merge()).await;
    let (receipt, _) = record(&c, Fit::AlternateBranch).await;
    engine(&c, "finishing").await;
    poll_again(&c);
    assert_eq!(host.pass().await, 0);
    unchanged(&c, receipt).await;
    assert!(show(&c).await["current_revision"]["published_head"].is_null());
}

async fn settle_external(c: &Case) -> (StatusCode, Value) {
    let params = json!({"attempt_id":c.id.attempt_id,"operation_id":Uuid::new_v4(),
        "published_head":"7".repeat(40),"reason":"PR #1 merged outside AQ at the exact head"});
    command(&c.env.f.state, "attempt.settle_external", params).await
}

/// Task a2b9c1e0 (PR #839, merge operation dde692ef): a check wait saw the
/// exact published head merged outside AQ, and the playbook then created its
/// merge, which waited at the owner's queue hold. The old probe retired only a
/// changed head, so the running row kept the merge fence
/// (`attempt.settle_external`: merge_in_flight) and hid the exact revision the
/// owner would release. The bounded probe now ends only that wait.
#[tokio::test]
async fn exact_head_merged_before_a_held_merge_ends_only_the_wait() {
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
        "the owner reviews the exact published head",
    );
    apply(&c, "task.delivery.hold", queue.clone()).await;
    assert_eq!(
        show(&c).await["current_revision"]["published_head"],
        c.id.head
    );

    // The owner merges the exact head on GitHub and a check wait records the
    // merged PR before the playbook creates its merge.
    let merge_sha = "6".repeat(40);
    let observed = |state| {
        let mut pr = Forge::pull_request(1, &c.id.head);
        pr.state = state;
        Some(aq_delivery::TaskPullRequest {
            pull_request: pr,
            head_branch: format!("aq/{}", c.id.task_id),
            merge_sha: Some(merge_sha.clone()),
        })
    };
    sqlx::query("UPDATE delivery_pull_requests SET state='merged' WHERE task_id=$1")
        .bind(c.id.task_id)
        .execute(&c.pool)
        .await
        .unwrap();
    let merge = host.intent(
        &c,
        &run,
        "pull_request.merge",
        json!({"method":"merge","expected_head_sha":c.id.head}),
    );
    let operation: Uuid = serde_json::from_value(host.accept(&merge).await).unwrap();
    assert_eq!(host.pass().await, 0, "the queue hold gates the merge");

    // The reported state: the waiting merge owns the fence and the owner
    // cannot name the exact revision to release.
    let mut conn = c.pool.acquire().await.unwrap();
    assert_eq!(
        publication::in_flight_operation(&mut conn, c.id.report_id, None)
            .await
            .unwrap(),
        Some(operation)
    );
    drop(conn);
    let (status, refusal) = settle_external(&c).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert!(refusal.to_string().contains("merge_in_flight"), "{refusal}");
    assert!(
        refusal.to_string().contains(&operation.to_string()),
        "{refusal}"
    );
    assert!(show(&c).await["current_revision"]["published_head"].is_null());
    let approval = release(&c, &queue, c.id.report_id, Some(&c.id.head));
    assert_eq!(
        command(&c.env.f.state, "task.delivery.release", approval.clone())
            .await
            .0,
        StatusCode::CONFLICT
    );

    // A possible dispatch is never probed, and an open PR is no evidence.
    let (_, request): (Uuid, Value) = sqlx::query_as(
        "SELECT operation_id,request FROM playbook_host_operations WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    let mut started = request.clone();
    started["delivery_admission_started"] = json!(1);
    for (frozen, forge) in [
        (&started, observed(aq_delivery::PullRequestState::Merged)),
        (&request, observed(aq_delivery::PullRequestState::Open)),
    ] {
        sqlx::query("UPDATE playbook_host_operations SET request=$2 WHERE operation_id=$1")
            .bind(operation)
            .bind(frozen)
            .execute(&c.pool)
            .await
            .unwrap();
        *c.forge.merge_observation.lock().unwrap() = forge;
        poll_again(&c);
        assert_eq!(host.pass().await, 0);
    }
    assert_eq!(c.forge.merge_reads.load(Ordering::SeqCst), 1);

    // Merged evidence is read again only after the bounded probe interval.
    *c.forge.merge_observation.lock().unwrap() = observed(aq_delivery::PullRequestState::Merged);
    poll_again(&c);
    assert_eq!(host.pass().await, 0);
    assert_eq!(c.forge.merge_reads.load(Ordering::SeqCst), 1);
    c.env.f.time.fetch_add(300_000, Ordering::SeqCst);
    assert_eq!(host.pass().await, 1);
    assert_eq!(c.forge.merge_reads.load(Ordering::SeqCst), 2);
    c.env.f.time.fetch_add(300_000, Ordering::SeqCst);
    assert_eq!(host.pass().await, 0);
    assert_eq!(
        c.forge.merge_reads.load(Ordering::SeqCst),
        2,
        "one terminal answer"
    );

    // The auditable terminal answer, without dispatch, merge evidence or approval.
    let (status, detail): (String, String) = sqlx::query_as(
        "SELECT status,request->>'obsolete_merge_wait' FROM playbook_host_operations
         WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(status, "not_mergeable");
    for part in [c.id.head.as_str(), &merge_sha, "result.delivery.merged"] {
        assert!(detail.contains(part), "{detail}");
    }
    let decision: (String, String, String) =
        sqlx::query_as("SELECT decision,reason,detail FROM delivery_decisions WHERE result_id=$1")
            .bind(c.id.report_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(decision, ("held".into(), "not_mergeable".into(), detail));
    let untouched: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT 1 FROM delivery_admission_releases WHERE result_id=$1)
          AND NOT EXISTS(SELECT 1 FROM delivery_approved_merge_dispatches WHERE result_id=$1)
          AND NOT EXISTS(SELECT 1 FROM delivery_merge_evidence WHERE result_id=$1)
          AND NOT EXISTS(SELECT 1 FROM profiled_auto_settlements WHERE report_id=$1 AND disposition<>'held')",
    )
    .bind(c.id.report_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert!(untouched && c.env.holds_task().await);
    assert_eq!(show(&c).await["active"], true, "the owner hold stays");
    assert_no_enqueue(&c).await;
    assert_eq!(c.pushes().len(), 1);
    assert_eq!(
        host.service
            .collect_result_ready(&host.runtime, 8)
            .await
            .unwrap(),
        0
    );

    // The fence is gone. The published result is settled through its merge
    // receipt, not as external delivery.
    let mut conn = c.pool.acquire().await.unwrap();
    assert_eq!(
        publication::in_flight_operation(&mut conn, c.id.report_id, None)
            .await
            .unwrap(),
        None
    );
    drop(conn);
    let (status, refusal) = settle_external(&c).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    assert!(
        !refusal.to_string().contains("merge_in_flight"),
        "{refusal}"
    );

    // Partial settlement: the exact receipt is recorded and names the revision
    // the owner can release; its replay waits for that release.
    let (receipt, replay) = record(&c, Fit::Exact).await;
    assert_eq!(replay["state"], "held");
    let current = show(&c).await;
    assert_eq!(current["active"], true);
    assert_eq!(current["current_revision"]["published_head"], c.id.head);
    assert_no_enqueue(&c).await;
    apply(&c, "task.delivery.release", approval).await;
    let mut tx = c.pool.begin().await.unwrap();
    let replay = schedule(&mut tx, receipt, NOW as i64).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(replay["state"], "queued");
    assert!(c.env.holds_task().await);
}

/// Task 44e974bc (task a931e165, PR #839, hold 8d853d71, merge dde692ef): the
/// queue holds predate publication, so no activation names the merged tuple,
/// and the playbook's merge kept waiting after the exact head merged on
/// GitHub. With the receipt recorded, no open revision remained, release
/// refused and the wait never ended. A release now names (or derives) the
/// receipt's exact PR and head, the recorded merge settles the result through
/// the normal gates, and the stale wait answers `merged`.
#[tokio::test]
async fn a_queue_hold_from_before_publication_is_released_against_the_external_merge() {
    use aq_server::playbooks::{
        domain::delivery_decisions as decisions, host_adapters::ServerSettlement,
    };
    let c = Box::pin(Case::new()).await;
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    c.forge.green_queue.store(true, Ordering::SeqCst);
    *c.forge.branch.lock().unwrap() = Some(None);
    let named = hold(c.id.project_id, c.id.task_id, "queue", "owner accepts PR");
    let derived = hold(c.id.project_id, c.id.task_id, "queue", "checks passed");
    for queue in [&named, &derived] {
        let saved = apply(&c, "task.delivery.hold", queue.clone()).await;
        assert!(saved["activation"]["pull_request"].is_null());
    }
    let host = Host::new(&c).await;
    let run = host.announce(c.id.report_id).await;
    host.publish_and_check(&c, &run, &c.id.head).await;
    let merge = host.intent(
        &c,
        &run,
        "pull_request.merge",
        json!({"method":"merge","expected_head_sha":c.id.head}),
    );
    let waiting: Uuid = serde_json::from_value(host.accept(&merge).await).unwrap();
    assert_eq!(host.pass().await, 0, "the queue holds gate the merge");

    // The exact head merged on GitHub and its receipt is recorded. The
    // reported state: no open revision is left to name.
    let (receipt, _) = record(&c, Fit::Exact).await;
    let scope = json!({"project_id":c.id.project_id,"task_id":c.id.task_id});
    let holds = || async { apply(&c, "task.delivery.show", scope.clone()).await["holds"].clone() };
    for held in holds().await.as_array().unwrap() {
        assert_eq!(held["active"], true);
        assert!(held["current_revision"]["published_head"].is_null());
    }

    // Only the receipt's exact PR and head can be approved.
    let mut other_pr = release(&c, &named, c.id.report_id, Some(&c.id.head));
    other_pr["pull_request"] = json!(2);
    let mut head_only = release(&c, &named, c.id.report_id, Some(&c.id.head));
    head_only.as_object_mut().unwrap().remove("pull_request");
    for refused in [
        release(&c, &named, c.id.report_id, Some(&"5".repeat(40))),
        other_pr,
        head_only,
        release(&c, &named, Uuid::new_v4(), Some(&c.id.head)),
    ] {
        let (status, body) = command(&c.env.f.state, "task.delivery.release", refused).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }
    let none: i64 =
        sqlx::query_scalar("SELECT count(*) FROM delivery_admission_releases WHERE result_id=$1")
            .bind(c.id.report_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(none, 0);

    // Omitted, the tuple comes from the receipt; named, it must match it.
    let omitted = release(&c, &derived, c.id.report_id, None);
    let first = apply(&c, "task.delivery.release", omitted.clone()).await;
    assert_eq!(first["pull_request"], json!(1));
    assert_eq!(first["published_head"], json!(c.id.head));
    assert_eq!(apply(&c, "task.delivery.release", omitted).await, first);
    poll_again(&c);
    assert_eq!(host.pass().await, 0, "one hold is still active");
    let approved = release(&c, &named, c.id.report_id, Some(&c.id.head));
    let second = apply(&c, "task.delivery.release", approved.clone()).await;
    assert_eq!(apply(&c, "task.delivery.release", approved).await, second);
    for released in holds().await.as_array().unwrap() {
        assert_eq!(released["active"], false);
        assert_eq!(released["current_revision"]["pull_request"], json!(1));
        assert_eq!(
            released["current_revision"]["published_head"],
            json!(c.id.head)
        );
    }
    poll_again(&c);
    assert_eq!(host.pass().await, 0, "the old wait never dispatches");
    assert_no_enqueue(&c).await;
    assert!(c.env.holds_task().await);

    // The recorded merge settles the result through the normal gates.
    let port = ServerSettlement(c.env.f.state.clone());
    let ids = (c.id.task_id, c.id.report_id);
    let decided = decisions::settle_recorded_merge(&port, &c.pool, NOW as i64, ids);
    assert_eq!(decided.await.unwrap().as_deref(), Some("completed"));
    assert!(!c.env.holds_task().await);

    // The stale merge wait settles as merged, with no forge write.
    poll_again(&c);
    assert_eq!(host.pass().await, 1);
    let status: String =
        sqlx::query_scalar("SELECT status FROM playbook_host_operations WHERE operation_id=$1")
            .bind(waiting)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(status, "merged");
    assert_ne!(waiting, receipt);
    assert_no_enqueue(&c).await;
    assert_eq!(c.pushes().len(), 1);
    assert_eq!(c.forge.merge_reads.load(Ordering::SeqCst), 0);
}
