use super::*;
use aq_server::{build_admin_router, stall::followthrough};
use aq_stall_ladder::followthrough::{Actor, Finding, Ledger, Outcome, Status, TaskState};
use common::{native_started, profiled};
use std::time::Duration;
use tower::ServiceExt;

async fn finding(pool: &sqlx::PgPool) -> Finding {
    let sqlx::types::Json(ledger): sqlx::types::Json<Ledger> =
        sqlx::query_scalar("SELECT ledger FROM supervisor_followthrough WHERE singleton")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(ledger.findings.len(), 1, "{ledger:?}");
    ledger.findings.into_values().next().unwrap()
}

#[tokio::test]
async fn stalled_repair_survives_restart_and_closes_after_three_worker_starts() {
    let c = Box::pin(Case::new()).await;
    c.refusal_limit(1).await;
    let original = c.dispatch().await;
    c.journal.unavailable.store(true, Ordering::SeqCst);
    assert_eq!(c.duplicate().await.outcome, "refused");
    assert_eq!(
        c.decision().await,
        Some(("held".into(), Some("publication_stuck".into())))
    );
    let now = NOW + 16 * 60_000;
    c.env.f.time.store(now as i64, Ordering::SeqCst);

    let state = &c.env.f.state;
    let workspace = c.env.f.selection.lineage.workspace_id;
    let mut workers = Vec::new();
    for _ in 0..3 {
        let lineage = aq_selection::TaskLineage {
            workspace_id: workspace,
            project_id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
        };
        let mut worker =
            profiled::fixture_on(c.env.f.db.clone(), Some((c.env.f.actor, lineage.clone()))).await;
        worker.state.config = state.config.clone();
        profiled::insert_project_binding(&worker, &c.pool, NOW, false).await;
        let mut node = c.env.recovery.active.lock().unwrap().clone();
        node["id"] = json!(lineage.task_id);
        node["metadata"] = json!({"aq:project_id":lineage.project_id});
        c.env.recovery.downstream.lock().unwrap().push(node);
        workers.push(worker);
    }
    let worker_project = workers[0].selection.lineage.project_id;
    // The cause and one dependent have project supervisors. The command is
    // global-only, including when both projects share a Graph workspace.
    for scope in [None, Some(c.id.project_id), Some(worker_project)] {
        common::supervisor::session_token(&c.pool, scope, now - 1).await;
    }

    // Drop the ledger receipt as if the supervisor died after AQ admitted
    // the real command. Mail for the original finding is still committed.
    sqlx::raw_sql(
        "CREATE FUNCTION lose_followthrough_receipt() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN IF jsonb_path_exists(NEW.ledger, '$.findings.*.actions[*].outcome ? (@.kind == \"done\")')
          THEN RAISE EXCEPTION 'fixture: lost follow-through command receipt'; END IF;
          RETURN NEW;
         END $$;
         CREATE TRIGGER lose_followthrough_receipt BEFORE UPDATE ON supervisor_followthrough
          FOR EACH ROW EXECUTE FUNCTION lose_followthrough_receipt();",
    ).execute(&c.pool).await.unwrap();
    let router = build_admin_router(state.clone());
    let crash = followthrough::sweep(state, &router).await.unwrap_err();
    assert!(
        crash
            .to_string()
            .contains("lost follow-through command receipt"),
        "{crash:#}"
    );
    let opened = finding(&c.pool).await;
    assert_eq!(opened.owner, Actor::ProjectSupervisor(c.id.project_id));
    assert_eq!(opened.cause.state, "publication_stuck");
    assert_eq!(opened.affected.len(), 3);
    for worker in &workers {
        let lineage = &worker.selection.lineage;
        let affected = &opened.affected[&lineage.task_id];
        assert_eq!(affected.project, Some(lineage.project_id));
        assert_eq!(affected.state, Some(TaskState::Waiting));
    }
    assert_eq!(opened.actions.len(), 1);
    let action = &opened.actions[0];
    assert_eq!(action.actor, Actor::GlobalSupervisor);
    assert_eq!(action.command, "result.publication.redispatch");
    assert_eq!(action.outcome, Outcome::Pending);
    assert_eq!(opened.next_check_ms, now + 5 * 60_000);
    assert!(
        c.decision().await.is_none(),
        "the owner route lifted the hold"
    );
    let authorize: Value = sqlx::query_scalar(
        "SELECT request FROM retained_publication_redispatch_requests WHERE operation_id=$1",
    )
    .bind(action.id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(authorize["publication_operation_id"], json!(original));
    assert_eq!(authorize["actor_id"], json!(c.env.f.actor));
    assert_eq!(authorize["hold_cleared"], true);
    let inbox_count = || {
        sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM mailbox_messages m JOIN supervisor_conversation_ids i ON i.inbox_id=m.thread_id
         WHERE m.body LIKE '%'||$1||'%'",
    ).bind(opened.id.to_string()).fetch_one(&c.pool)
    };
    assert_eq!(inbox_count().await.unwrap(), 3);

    sqlx::query("DROP TRIGGER lose_followthrough_receipt ON supervisor_followthrough")
        .execute(&c.pool)
        .await
        .unwrap();
    drop(router);
    let restarted = aq_server::AppState {
        store: c.env.f.db.store().await,
        ..state.clone()
    };
    let router = build_admin_router(restarted.clone());
    followthrough::sweep(&restarted, &router).await.unwrap();
    let resumed = finding(&c.pool).await;
    assert_eq!(resumed.id, opened.id);
    assert_eq!(resumed.actions[0].id, action.id);
    assert_eq!(resumed.actions[0].outcome, Outcome::Done);
    assert_eq!(
        inbox_count().await.unwrap(),
        3,
        "opening mail is not duplicated"
    );
    let authorizations: i64 =
        sqlx::query_scalar("SELECT count(*) FROM retained_publication_redispatch_requests")
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(authorizations, 1);

    c.journal.push_allowed.store(true, Ordering::SeqCst);
    let (step, publication) = c.duplicate_with_id().await;
    retainable(&step);
    assert_eq!(step.outcome, "published");
    assert_eq!(c.pushes(), [(publication, None, Some(c.id.head.clone()))]);
    assert_eq!(c.redispatch(publication).await.2, Some(action.id));
    // This fixture steps the publisher directly. Retain its terminal answer
    // as the host would before the playbook uses it to settle the result.
    sqlx::query("UPDATE playbook_host_operations SET status='published',output=$2,completed_at_ms=$3 WHERE operation_id=$1")
        .bind(publication).bind(&step.output).bind(now as i64).execute(&c.pool).await.unwrap();
    assert_eq!(complete(&c.env).await, Settled::Completed);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    assert!(!c.env.holds_task().await);

    followthrough::sweep(&restarted, &router).await.unwrap();
    let verifying = finding(&c.pool).await;
    assert!(matches!(verifying.status, Status::Verifying { .. }));
    assert!(
        verifying
            .affected
            .values()
            .all(|a| a.state == Some(TaskState::Ready) && a.picked_up_at_ms.is_none())
    );

    let (stop, receiver) = tokio::sync::watch::channel(false);
    let runner = tokio::spawn(followthrough::run(restarted, router, receiver));
    for (index, worker) in workers.into_iter().enumerate() {
        let (worker, request) = native_started::setup_fixture(worker, true, true, None).await;
        // This fixture has an already granted launch, with a one-second
        // validity window. Record its worker start through the real handler.
        worker.time.store((NOW + 1) as i64, Ordering::SeqCst);
        let response = aq_server::build_worker_router(worker.state.clone())
            .oneshot(
                axum::http::Request::post("/v1/worker/profiled/started")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {}", worker.credential))
                    .body(axum::body::Body::from(
                        serde_json::to_vec(&request).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let receipt: aq_admission::started::Receipt = serde_json::from_slice(&bytes).unwrap();
        receipt.validate_for(&request).unwrap();

        // The minute fallback is too late for this test. A real started
        // receipt wakes the running supervisor through PostgreSQL.
        let picked_up = index + 1;
        let observed = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let found = finding(&c.pool).await;
                if found.affected.len() == 3 - picked_up {
                    break found;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("worker start wakes follow-through");
        assert_eq!(observed.id, opened.id);
        assert!(
            !observed
                .affected
                .contains_key(&worker.selection.lineage.task_id)
        );
        assert_eq!(
            matches!(observed.status, Status::Resolved { .. }),
            picked_up == 3
        );
    }
    tokio::time::timeout(Duration::from_secs(8), async {
        while inbox_count().await.unwrap() < 4 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the resolved finding reaches the inbox");
    stop.send(true).unwrap();
    runner.await.unwrap();
    assert_eq!(
        inbox_count().await.unwrap(),
        4,
        "the closing notice is delivered once"
    );
}
