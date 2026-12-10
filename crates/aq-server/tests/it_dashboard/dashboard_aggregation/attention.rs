use super::*;

fn classified_task(project: uuid::Uuid, task: uuid::Uuid) -> aq_internal_work::Request {
    use aq_internal_work::{Affected, AnswerShape, Purpose, Request as Work};
    Work {
        purpose: Purpose::RoutingClassification,
        instructions: "Classify the task.".into(),
        input: "Task: fix the login page".into(),
        answer: AnswerShape::Choice {
            choices: vec!["small".into(), "large".into()],
            rationale_max_bytes: 512,
        },
        blocking: false,
        affected: Affected {
            kind: "task".into(),
            id: task.to_string(),
            project_id: Some(project),
        },
        deadline_ms: 60_000,
        max_output_bytes: 4_096,
        escalate: true,
        profile_override: None,
        agent: None,
    }
}

/// Owner decision 2026-12-09: a failed internal run a supervisor could not fix
/// is no attention entry and no `needs_you`; the internal work runs read still
/// shows it with its diagnosis until it is resolved.
#[tokio::test]
async fn owner_escalated_internal_run_is_not_attention_and_stays_on_its_own_read() {
    use aq_internal_work::store;
    use uuid::Uuid;
    let f = common::profiled::fixture().await;
    common::profiled::insert(&f).await;
    let pool = f.db.pool().await;
    let project = f.selection.lineage.project_id;
    let task = Uuid::new_v4();
    let work = classified_task(project, task);
    let failed = store::submit(&pool, &work, &[], 1_000).await.unwrap();
    assert_eq!(store::escalate_due(&pool, 1_000).await.unwrap().len(), 1);
    let diagnosis = "profile internal has no working model";
    store::mark_owner(&pool, failed, diagnosis, 2_000)
        .await
        .unwrap();
    let app = aq_server::build_admin_router(f.state.clone());
    let (status, body) = read(&app, "/api/v1/overview").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains(&failed.to_string()), "{body}");
    assert!(
        !body["data"]["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["source"] == "internal_work"),
        "{body}"
    );
    let (status, list) = read(&app, "/api/v1/attention?kind=internal_work").await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(
        list["data"]["items"].as_array().unwrap().is_empty(),
        "{list}"
    );
    let (status, run) = read(&app, &format!("/api/internal-work/runs/{failed}")).await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(run["escalation"], "owner", "{run}");
    assert_eq!(run["diagnosis"], diagnosis);
    assert_eq!(run["affected"]["id"], task.to_string());
    store::resolve(&pool, failed).await.unwrap();
    let (_, run) = read(&app, &format!("/api/internal-work/runs/{failed}")).await;
    assert_eq!(run["escalation"], "resolved", "{run}");
}

async fn post(app: &axum::Router, id: &str, revision: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/attention/{id}/dismiss"))
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"expected_revision": revision}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Nothing in the list is dismissible any more, but the dismissal endpoint keeps
/// working for older clients: a dismissal is recorded per principal and pinned
/// to the revision, replays, and is refused for decisions, questions and
/// review gates. It never resolves the run.
#[tokio::test]
async fn the_dismissal_endpoint_still_records_dismissals_for_older_clients() {
    use aq_internal_work::store;
    use uuid::Uuid;
    let f = common::profiled::fixture().await;
    common::profiled::insert(&f).await;
    let pool = f.db.pool().await;
    let project = f.selection.lineage.project_id;
    let mut runs = vec![];
    for _ in 0..3 {
        let work = classified_task(project, Uuid::new_v4());
        let run = store::submit(&pool, &work, &[], 1_000).await.unwrap();
        store::mark_owner(&pool, run, "no working model", 2_000)
            .await
            .unwrap();
        runs.push(run);
    }
    let app = aq_server::build_admin_router(f.state.clone());
    let (status, bootstrap) = read(&app, "/api/v1/bootstrap").await;
    assert_eq!(status, StatusCode::OK, "{bootstrap}");
    assert!(
        bootstrap["data"]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cap| cap["name"] == "attention.dismiss" && cap["enabled"] == true)
    );
    // The fixture's worker has never sent a heartbeat: not attention either.
    let (status, list) = read(&app, "/api/v1/attention").await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(
        list["data"]["items"].as_array().unwrap().is_empty(),
        "{list}"
    );
    // With the decision owner unmounted the total is unknown, not zero.
    assert!(list["data"]["total"]["value"].is_null(), "{list}");
    let revision = |run: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT xmin::text FROM internal_tasks WHERE id=$1")
                .bind(run)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let cleared = format!("internal_work:{}", runs[0]);
    let pin = revision(runs[0]).await;
    let (status, first) = post(&app, &cleared, &pin).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["dismissed"], true);
    f.time.fetch_add(100, std::sync::atomic::Ordering::SeqCst);
    let (status, replay) = post(&app, &cleared, &pin).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(first, replay);
    for kind in ["decision", "question", "blocked"] {
        let (status, body) = post(&app, &format!("{kind}:{}", Uuid::new_v4()), "1").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "attention_not_dismissible");
    }
    let open: i64 =
        sqlx::query_scalar("SELECT count(*) FROM internal_tasks WHERE escalation='owner'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(open, 3, "dismissal never resolves the run");

    // A changed source revision rejects the old pin, including a replay.
    sqlx::query("UPDATE internal_tasks SET diagnosis='new diagnosis' WHERE id=$1")
        .bind(runs[0])
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = post(&app, &cleared, &pin).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "attention_revision_changed");
    let new_pin = revision(runs[0]).await;
    assert_ne!(pin, new_pin);
    assert_eq!(post(&app, &cleared, &new_pin).await.0, StatusCode::OK);

    // An already-gone subject is successful and replays the same record.
    let gone = format!("internal_work:{}", Uuid::new_v4());
    let (status, first) = post(&app, &gone, "1").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(post(&app, &gone, "1").await.1, first);

    // Both protected affected kinds are refused even under an internal_work id.
    for kind in ["decision", "question"] {
        let work = internal_request(kind, &Uuid::new_v4().to_string(), Some(project));
        let run = store::submit(&pool, &work, &[], 1_000).await.unwrap();
        store::mark_owner(&pool, run, "needs a decision", 2_000)
            .await
            .unwrap();
        let id = format!("internal_work:{run}");
        assert_eq!(
            post(&app, &id, &revision(run).await).await.0,
            StatusCode::CONFLICT
        );
    }

    // Authorization is rechecked even on replay of an existing dismissal.
    sqlx::query("UPDATE users SET role='viewer' WHERE id=$1")
        .bind(f.actor)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        post(&app, &cleared, &new_pin).await.0,
        StatusCode::FORBIDDEN
    );
}
