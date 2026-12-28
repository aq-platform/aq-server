use super::*;
use aq_server::{
    milestones::present::{Present, store},
    results_feedback::highlights::{
        ObservedTask, finish_scan, highlights, observe, observe_scan, progress,
    },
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
            dependency_findings: vec![],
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
    // Project-scoped cursors preserve the same ordering as the all-project read.
    let path = format!("/api/v1/results/highlights?scope=project&project_id={project}&limit=1");
    let (status, scoped_first) = send(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{scoped_first}");
    let cursor = scoped_first["data"]["next_cursor"].as_str().unwrap();
    let (status, scoped_next) =
        send(&app, "GET", &format!("{path}&cursor={cursor}"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{scoped_next}");
    assert!(scoped_next["data"]["next_cursor"].is_null());
    assert_eq!(scoped_first["data"]["items"], first["data"]["items"]);
    assert_eq!(scoped_next["data"]["items"], second["data"]["items"]);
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

    // Bulk historical claims exercise SQL pagination above the former 1,000
    // result cap. Disable owner triggers only for synthetic fixture creation;
    // all route reads use the normal database role and router.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "WITH copies AS (
          SELECT gen_random_uuid() AS id,gen_random_uuid() AS op,r.*
          FROM profiled_result_reports r CROSS JOIN generate_series(1,5000) n WHERE report_id=$1
         ), bodies AS (
          SELECT *,convert_to((convert_from(report_bytes,'UTF8')::jsonb ||
           jsonb_build_object('report_id',id,'operation_id',op))::text,'UTF8') AS body FROM copies
         )
         INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,supersedes,
          report_bytes,report_digest,receipt_bytes,outcome_artifact_id)
         SELECT id,attempt_id,node_id,op,NULL,body,encode(sha256(body),'hex'),
          convert_to((convert_from(receipt_bytes,'UTF8')::jsonb || jsonb_build_object(
           'report_id',id,'operation_id',op,'report_digest',encode(sha256(body),'hex')))::text,'UTF8'),
          outcome_artifact_id FROM bodies",
    ).bind(report.report_id).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO result_aggregates(result_id) SELECT report_id FROM profiled_result_reports WHERE report_id<>$1")
        .bind(report.report_id).execute(&mut *tx).await.unwrap();
    sqlx::query(
        "INSERT INTO result_revision_pins SELECT r.report_id,r.report_id,r.report_digest,$2,$3,$4,
         '{\"revision\":\"0\",\"requirements\":[]}'::jsonb FROM profiled_result_reports r WHERE r.report_id<>$1",
    ).bind(report.report_id).bind(project).bind(Uuid::new_v4()).bind(now-1000)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO result_assessments(report_id) SELECT report_id FROM result_revision_pins WHERE report_id<>$1")
        .bind(report.report_id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM profiled_result_reports")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 5001);
    // Report local response measurements without a timing assertion. These
    // functional reads run against the same 5,001-result fixture as pagination.
    for route in [
        "/api/v1/results/highlights",
        "/api/v1/results/progress",
        "/api/v1/results",
    ] {
        let started = std::time::Instant::now();
        let (status, body) = send(&app, "GET", route, Value::Null).await;
        let elapsed = started.elapsed();
        assert_eq!(status, StatusCode::OK, "{body}");
        eprintln!("{route}: {elapsed:?} ({count} results)");
    }
    // Match the complete projection of the exact read, including presentation
    // and the assessment version, before checking a second SQL page.
    let detail_path = format!(
        "/api/v1/results/{}/revisions/{}",
        report.report_id,
        inspector["data"]["items"][0]["revision"]["revision"]
            .as_str()
            .unwrap()
    );
    let (status, detail) = send(&app, "GET", &detail_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let (status, all) = send(&app, "GET", "/api/v1/results", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(all["data"]["items"].as_array().unwrap().len(), 20);
    assert_eq!(all["data"]["items"][0], detail["data"]);
    let cursor = all["data"]["next_cursor"].as_str().unwrap();
    let (status, next) = send(
        &app,
        "GET",
        &format!("/api/v1/results?cursor={cursor}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{next}");
    assert_eq!(next["data"]["items"].as_array().unwrap().len(), 20);
    assert!(
        next["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| all["data"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|old| old["revision"]["report_id"] != item["revision"]["report_id"]))
    );
    let (status, inspector) = send(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{inspector}");
    assert_eq!(inspector["data"]["items"].as_array().unwrap().len(), 1);

    // A newer delivery in a second project leads the global feed but cannot
    // leak into the first project's feed or progress numbers.
    let other_project = Uuid::new_v4();
    let other_task = Uuid::new_v4();
    let mut other = task(
        other_task,
        "Launch search",
        &["shop"],
        "active",
        Some(8),
        1,
        now,
    );
    observe_scan(&pool, other_project, std::slice::from_ref(&other), now)
        .await
        .unwrap();
    other.task_state = "completed".into();
    other.version = 2;
    other.updated_at_ms = now + 1;
    assert_eq!(
        observe_scan(&pool, other_project, &[other], now + 1)
            .await
            .unwrap(),
        1
    );
    let (status, global) = send(
        &app,
        "GET",
        "/api/v1/results/highlights?scope=all_authorized&limit=1",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{global}");
    assert_eq!(
        global["data"]["items"][0]["project_id"],
        json!(other_project)
    );
    let path = format!("/api/v1/results/highlights?scope=project&project_id={project}");
    let (status, scoped) = send(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{scoped}");
    assert_eq!(scoped["data"]["items"].as_array().unwrap().len(), 2);
    assert!(
        scoped["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["project_id"] == json!(project))
    );
    let entries = progress(&pool, Some(other_project), now + 1, 500)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!((entries[0].tasks_completed, entries[0].tasks_total), (1, 1));
    assert_eq!(
        (entries[0].points_completed, entries[0].points_total),
        (8, 8)
    );
}

// A full scan must be visible before deciding a label has no open work.
#[tokio::test]
async fn complete_scan_considers_new_tasks_and_removals_before_celebrating() {
    let f = fixture().await;
    let pool = f.db.pool().await;
    let project = f.selection.lineage.project_id;
    let (first, later, removed) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let baseline = [
        task(first, "First", &["spec"], "active", Some(2), 1, 100),
        task(removed, "Retired", &["spec"], "active", None, 1, 100),
    ];
    assert_eq!(
        observe_scan(&pool, project, &baseline, 100).await.unwrap(),
        0
    );
    // Graph's first page can contain only the completion, while a later page
    // introduces a new open task. The retired task also disappears this scan.
    let scan = [
        task(first, "First", &["spec"], "completed", Some(2), 2, 200),
        task(later, "Later", &["spec"], "active", None, 1, 200),
    ];
    assert_eq!(observe_scan(&pool, project, &scan, 200).await.unwrap(), 0);
    let entries = progress(&pool, Some(project), 200, 500).await.unwrap();
    assert_eq!((entries[0].tasks_completed, entries[0].tasks_total), (1, 2));
    // Dropping the open task and completing the remaining task in one scan
    // must not let the removed task suppress the spec card.
    let scan = [
        task(first, "First", &["spec"], "active", Some(2), 3, 300),
        task(later, "Later", &["spec"], "active", None, 1, 200),
    ];
    assert_eq!(observe_scan(&pool, project, &scan, 300).await.unwrap(), 0);
    let scan = [task(
        first,
        "First",
        &["spec"],
        "completed",
        Some(2),
        4,
        400,
    )];
    assert_eq!(observe_scan(&pool, project, &scan, 400).await.unwrap(), 1);
    assert_eq!(observe_scan(&pool, project, &scan, 400).await.unwrap(), 0);
    let cards = highlights(&pool, Some(project), None, 10).await.unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].delivered_tasks.len(), 1);
    assert_eq!(cards[0].delivered_tasks[0].title, "First");
}

#[tokio::test]
async fn failed_blocked_canceled_and_incomplete_milestones_have_no_highlight() {
    Box::pin(undelivered_milestones()).await;
}
async fn undelivered_milestones() {
    for outcome in [
        transport::ProcessOutcome::Failed,
        transport::ProcessOutcome::Unknown,
    ] {
        let (f, start, mut report) = prepare(true, false).await;
        let pool = f.db.pool().await;
        let project = f.selection.lineage.project_id;
        let id = f.selection.lineage.task_id;
        let now = (f.state.clock)().timestamp_millis();
        sqlx::query("INSERT INTO result_task_policies(project_id,task_id,revision,requirements) VALUES($1,$2,1,'[]')")
            .bind(project).bind(id).execute(&pool).await.unwrap();
        store(
            &f.state,
            project,
            report.binding.attempt_id,
            Present {
                api_version: 1,
                attempt_id: None,
                headline: "Checkout is available".into(),
                summary: "Customers can now place orders. Staff can focus on fulfillment.".into(),
                demo_url: None,
                files: vec![],
                dependency_findings: vec![],
            },
        )
        .await
        .unwrap();
        let auth = context(&f).await;
        stopped::record(&f.state, &auth, &native_started::stop_request(&start))
            .await
            .unwrap();
        report.outcome = outcome;
        report.conclusion = Label::new("Outcome: blocked; waiting for a dependency").unwrap();
        results::record(&f.state, &auth, &report).await.unwrap();
        // Failed or blocked attempts leave the Graph task active. A complete
        // presentation alone must not publish it, including on a later scan.
        for version in [1, 2] {
            let scan = [task(id, "Checkout", &[], "active", None, version, now)];
            assert_eq!(observe_scan(&pool, project, &scan, now).await.unwrap(), 0);
        }
        let scan = [task(id, "Checkout", &[], "canceled", None, 3, now)];
        assert_eq!(observe_scan(&pool, project, &scan, now).await.unwrap(), 0);
        assert!(
            highlights(&pool, Some(project), None, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }
    // A delivered milestone without a presentation also earns no card.
    let (f, _, report) = prepare(true, true).await;
    let pool = f.db.pool().await;
    let project = f.selection.lineage.project_id;
    let id = f.selection.lineage.task_id;
    let now = (f.state.clock)().timestamp_millis();
    sqlx::query("INSERT INTO result_task_policies(project_id,task_id,revision,requirements) VALUES($1,$2,1,'[]')")
        .bind(project).bind(id).execute(&pool).await.unwrap();
    results::record(&f.state, &context(&f).await, &report)
        .await
        .unwrap();
    let scan = [task(id, "Checkout", &[], "active", None, 1, now)];
    observe_scan(&pool, project, &scan, now).await.unwrap();
    let scan = [task(id, "Checkout", &[], "completed", None, 2, now)];
    assert_eq!(observe_scan(&pool, project, &scan, now).await.unwrap(), 0);
}
