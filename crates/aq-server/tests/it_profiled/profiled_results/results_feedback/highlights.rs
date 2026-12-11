use super::*;
use aq_server::{
    milestones::present::{Present, store},
    results_feedback::highlights::{ObservedTask, finish_scan, highlights, observe, progress},
};

fn task(
    id: Uuid,
    title: &str,
    labels: &[&str],
    state: &str,
    points: Option<i32>,
    version: i64,
    at: i64,
) -> ObservedTask {
    ObservedTask {
        task_id: id,
        title: title.into(),
        labels: labels.iter().map(|l| l.to_string()).collect(),
        task_state: state.into(),
        story_points: points,
        version,
        updated_at_ms: at,
    }
}

#[test]
fn graph_task_nodes_project_labels_points_and_liveness() {
    let workspace = Uuid::new_v4();
    let id = Uuid::new_v4();
    let mut node = json!({"id":id,"workspace_id":workspace,"kind":"task","title":"Ship checkout",
        "labels":["web","shop","web"],"task_state":"completed","metadata":{"aq:story_points":3},
        "version":4,"updated_at":"2026-12-10T12:00:00Z","deleted":false,"retired":false});
    let seen = ObservedTask::from_node(&node, workspace).unwrap();
    assert_eq!(seen.labels, ["shop", "web"]);
    assert_eq!(seen.story_points, Some(3));
    assert_eq!(seen.version, 4);
    assert_eq!(seen.updated_at_ms, 1_796_904_000_000);
    node["metadata"] = json!({});
    assert_eq!(
        ObservedTask::from_node(&node, workspace)
            .unwrap()
            .story_points,
        None
    );
    assert!(ObservedTask::from_node(&node, Uuid::new_v4()).is_none());
    node["retired"] = json!(true);
    assert!(ObservedTask::from_node(&node, workspace).is_none());
}

#[tokio::test]
async fn highlight_cards_and_progress_follow_task_completion() {
    Box::pin(highlight_flow()).await;
}
async fn highlight_flow() {
    let (f, start, report) = prepare(true, false).await;
    let pool = f.db.pool().await;
    let project = f.selection.lineage.project_id;
    let milestone = f.selection.lineage.task_id;
    let attempt = report.binding.attempt_id;
    let now = (f.state.clock)().timestamp_millis();
    // A summary-only milestone with a complete hand-in.
    sqlx::query("INSERT INTO result_task_policies(project_id,task_id,revision,requirements) VALUES($1,$2,1,'[]')")
        .bind(project).bind(milestone).execute(&pool).await.unwrap();
    store(
        &f.state,
        project,
        attempt,
        Present {
            api_version: 1,
            attempt_id: None,
            headline: "Customers can check out on their own".into(),
            summary:
                "Customers can now finish a purchase without staff help. Orders arrive faster."
                    .into(),
            demo_url: Some("https://example.test/demo".into()),
            files: vec![],
        },
    )
    .await
    .unwrap();
    let auth = context(&f).await;
    stopped::record(&f.state, &auth, &native_started::stop_request(&start))
        .await
        .unwrap();
    results::record(&f.state, &auth, &report).await.unwrap();
    // The progress window is a Setting; keep only recent completions.
    sqlx::query(
        "UPDATE result_feed_settings SET value=jsonb_set(value,'{progress_window_ms}','500')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let (ordinary, canceled, pending, legacy) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    // First complete scan is the baseline: an already completed task writes no card.
    let baseline = [
        task(
            milestone,
            "Ship checkout",
            &["shop", "web"],
            "active",
            Some(3),
            1,
            now - 100,
        ),
        task(
            ordinary,
            "Tidy order emails",
            &["shop"],
            "active",
            None,
            1,
            now - 100,
        ),
        task(
            canceled,
            "Gift cards",
            &["shop"],
            "active",
            Some(5),
            1,
            now - 100,
        ),
        task(
            pending,
            "Faster pages",
            &["web"],
            "active",
            Some(2),
            1,
            now - 100,
        ),
        task(
            legacy,
            "Old work",
            &["legacy"],
            "completed",
            Some(1),
            1,
            now - 900,
        ),
    ];
    assert_eq!(observe(&pool, project, &baseline, now).await.unwrap(), 0);
    let ids: Vec<Uuid> = baseline.iter().map(|t| t.task_id).collect();
    finish_scan(&pool, project, &ids, now).await.unwrap();
    assert!(highlights(&pool, None, None, 10).await.unwrap().is_empty());

    // A canceled task and an ordinary completed task write no card.
    let changes = [
        task(
            canceled,
            "Gift cards",
            &["shop"],
            "canceled",
            Some(5),
            2,
            now - 50,
        ),
        task(
            ordinary,
            "Tidy order emails",
            &["shop"],
            "completed",
            None,
            2,
            now - 40,
        ),
    ];
    assert_eq!(observe(&pool, project, &changes, now).await.unwrap(), 0);
    let entries = progress(&pool, Some(project), now, 500).await.unwrap();
    let entry = |label: &str| {
        entries
            .iter()
            .find(|e| e.label == label)
            .unwrap_or_else(|| panic!("{label}: {entries:?}"))
            .clone()
    };
    // Canceled work is left out; an unestimated task counts in tasks only.
    let shop = entry("shop");
    assert_eq!((shop.tasks_completed, shop.tasks_total), (1, 2));
    assert_eq!((shop.points_completed, shop.points_total), (0, 3));
    assert_eq!(shop.recent.len(), 1);
    let web = entry("web");
    assert_eq!((web.tasks_completed, web.tasks_total), (0, 2));
    assert_eq!((web.points_completed, web.points_total), (0, 5));
    assert!(entries.iter().all(|e| e.label != "legacy"), "{entries:?}");

    // Completing the milestone writes its card and finishes the shop label.
    let done = [task(
        milestone,
        "Ship checkout",
        &["shop", "web"],
        "completed",
        Some(3),
        2,
        now - 10,
    )];
    assert_eq!(observe(&pool, project, &done, now).await.unwrap(), 2);
    let again = [task(
        milestone,
        "Ship checkout",
        &["shop", "web"],
        "completed",
        Some(3),
        3,
        now - 5,
    )];
    assert_eq!(observe(&pool, project, &again, now).await.unwrap(), 0);
    let cards = highlights(&pool, None, None, 10).await.unwrap();
    assert_eq!(cards.len(), 2, "{cards:?}");
    let card = cards.iter().find(|c| c.task_id == Some(milestone)).unwrap();
    assert_eq!(card.headline, "Customers can check out on their own");
    assert_eq!(card.demo_url.as_deref(), Some("https://example.test/demo"));
    assert_eq!(card.labels, ["shop", "web"]);
    assert_eq!(card.delivered_at_ms, now - 10);
    assert!(card.delivered_tasks.is_empty());
    let spec = cards.iter().find(|c| c.task_id.is_none()).unwrap();
    assert_eq!(spec.label.as_deref(), Some("shop"));
    let mut titles: Vec<_> = spec
        .delivered_tasks
        .iter()
        .map(|t| t.title.as_str())
        .collect();
    titles.sort_unstable();
    assert_eq!(titles, ["Ship checkout", "Tidy order emails"]);
    assert!(
        highlights(&pool, Some(Uuid::new_v4()), None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let entries = progress(&pool, None, now, 500).await.unwrap();
    let shop = entries.iter().find(|e| e.label == "shop").unwrap();
    assert_eq!((shop.tasks_completed, shop.tasks_total), (2, 2));
    assert_eq!((shop.points_completed, shop.points_total), (3, 3));
    assert_eq!(shop.recent[0].task_id, milestone);
    let web = entries.iter().find(|e| e.label == "web").unwrap();
    assert_eq!(
        (web.tasks_completed, web.points_completed, web.points_total),
        (1, 3, 5)
    );

    // The HTTP reads page with a cursor, all projects and one project.
    let app = aq_server::build_admin_router(f.state.clone());
    let (status, first) = send(
        &app,
        "GET",
        "/api/v1/results/highlights?limit=1",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["data"]["items"].as_array().unwrap().len(), 1);
    let cursor = first["data"]["next_cursor"].as_str().unwrap();
    let path = format!("/api/v1/results/highlights?limit=1&cursor={cursor}");
    let (status, second) = send(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert!(second["data"]["next_cursor"].is_null(), "{second}");
    assert_ne!(
        first["data"]["items"][0]["id"],
        second["data"]["items"][0]["id"]
    );
    let path = format!("/api/v1/results/highlights?scope=project&project_id={project}");
    let (status, scoped) = send(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{scoped}");
    assert_eq!(scoped["data"]["items"].as_array().unwrap().len(), 2);
    let page: aq_dashboard_contract::Envelope<
        aq_dashboard_contract::feedback_contract::HighlightsPage,
    > = serde_json::from_value(scoped).unwrap();
    assert_eq!(page.data.items.len(), 2);
    let path = format!("/api/v1/results/progress?scope=project&project_id={project}");
    let (status, read) = send(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    let _: aq_dashboard_contract::Envelope<aq_dashboard_contract::feedback_contract::ProgressPage> =
        serde_json::from_value(read).unwrap();
    let (status, _) = send(
        &app,
        "GET",
        "/api/v1/results/progress?scope=project",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // The per-attempt feed pages in SQL and still serves the task inspector.
    let (status, all) = send(&app, "GET", "/api/v1/results?limit=1", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(all["data"]["items"].as_array().unwrap().len(), 1);
    let path = format!("/api/v1/results?task_id={milestone}");
    let (status, inspector) = send(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{inspector}");
    assert_eq!(
        inspector["data"]["items"][0]["result"]["task_id"],
        json!(milestone)
    );
    assert!(inspector["data"]["next_cursor"].is_null());
}
