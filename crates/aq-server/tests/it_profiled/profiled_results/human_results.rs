//! Actual SQL result recording and mounted human route, no browser/API fixtures.
use super::*;
use crate::common::supervisor::{supervised, supervisor_token};
use aq_server::profiled_execution::human_results::{self, Page};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use tower::ServiceExt;
async fn get(f: &Fixture, path: &str) -> (StatusCode, serde_json::Value) {
    let response = human_results::routes()
        .with_state(f.state.clone())
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    if status == StatusCode::OK {
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
    let bytes = to_bytes(response.into_body(), 262144).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}
async fn assert_native_profile_matches_legacy(f: &Fixture, path: &str, detail: &serde_json::Value) {
    let (status, mut v2) = get(f, &format!("{path}?profile=recorded_native_v2")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v2["coverage"], human_results::NATIVE_V2_COVERAGE);
    assert_eq!(v2["items"][0]["origin"], "legacy_prepare_v1");
    v2["items"][0].as_object_mut().unwrap().remove("origin");
    v2["coverage"] = json!(human_results::COVERAGE);
    assert_eq!(
        serde_json::to_vec(detail).unwrap(),
        serde_json::to_vec(&v2).unwrap(),
        "opt-in origin must not alter legacy metadata bytes/fields"
    );
}

#[tokio::test]
async fn human_metadata_projects_exact_revisions_corrections_and_bounded_pages() {
    let (f, _, report) = prepare(true, true).await;
    let auth = context(&f).await;
    let receipt = results::record(&f.state, &auth, &report).await.unwrap();
    let mut correction = report.clone();
    correction.report_id = Uuid::new_v4();
    correction.operation_id = Uuid::new_v4();
    correction.supersedes = Some(report.report_id);
    correction.conclusion = Label::new("corrected retained claim").unwrap();
    results::record(&f.state, &auth, &correction).await.unwrap();
    let (status, page) = get(&f, "/api/human/results?limit=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["coverage"], human_results::COVERAGE);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    let cursor = page["next_after"].as_str().unwrap();
    let (_, next) = get(&f, &format!("/api/human/results?limit=1&after={cursor}")).await;
    assert!(next["next_after"].is_null());
    assert_ne!(page["items"][0]["report_id"], next["items"][0]["report_id"]);
    let path = format!(
        "/api/human/results/{}/revisions/{}",
        report.report_id,
        receipt.report_digest.as_str()
    );
    let (status, detail) = get(&f, &path).await;
    assert_eq!(status, StatusCode::OK);
    let old = &detail["items"][0];
    assert_eq!(old["current_report_head"], false);
    assert_eq!(old["head_report_id"], json!(correction.report_id));
    assert_eq!(old["conclusion"], report.conclusion.as_str());
    assert_eq!(old["project_id"], json!(f.selection.lineage.project_id));
    assert_eq!(old["task_id"], json!(f.selection.lineage.task_id));
    assert!(old.get("origin").is_none(), "default v1 field set changed");
    assert_native_profile_matches_legacy(&f, &path, &detail).await;
    for forbidden in [
        "credential",
        "execution_spec",
        "launch_manifest",
        "accepted",
        "settled",
        "eligible",
        "stop",
        "identity",
    ] {
        assert!(old.get(forbidden).is_none(), "unexpected {forbidden}");
    }
    assert_eq!(
        get(
            &f,
            &format!(
                "/api/human/results/{}/revisions/{}",
                report.report_id,
                "f".repeat(64)
            )
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let (_, empty) = get(
        &f,
        &format!("/api/human/results?project_id={}", Uuid::new_v4()),
    )
    .await;
    assert!(empty["items"].as_array().unwrap().is_empty());
    assert!(
        human_results::read(
            &f.state,
            f.actor,
            &Page {
                project_id: Some(Uuid::new_v4()),
                ..Default::default()
            },
            Some((report.report_id, receipt.report_digest.as_str()))
        )
        .await
        .is_err()
    );
    assert_eq!(
        get(&f, "/api/human/results?limit=26").await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get(&f, "/api/human/results?limit=0").await.0,
        StatusCode::BAD_REQUEST
    );
    if std::env::var("AQ_TEST_RETAIN_RESULTS_DEMO").as_deref() == Ok("1") {
        // Explicit isolated preview fixture, after assertions. No provider run.
        let name: String = sqlx::query_scalar("SELECT current_database()")
            .fetch_one(&f.db.pool().await)
            .await
            .unwrap();
        std::mem::forget(f.db.clone());
        eprintln!(
            "retained_results_demo_database={name} report_id={} revision={}",
            report.report_id,
            receipt.report_digest.as_str()
        );
    }
}
#[tokio::test]
async fn stopped_without_report_is_empty_and_current_viewer_cannot_read_results() {
    let (f, _, report) = prepare(true, true).await;
    let (_, page) = get(&f, "/api/human/results").await;
    assert!(page["items"].as_array().unwrap().is_empty());
    let auth = context(&f).await;
    results::record(&f.state, &auth, &report).await.unwrap();
    sqlx::query("UPDATE users SET role='viewer' WHERE id=$1")
        .bind(f.actor)
        .execute(&f.db.pool().await)
        .await
        .unwrap();
    assert_eq!(get(&f, "/api/human/results").await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        get(&f, "/api/human/results?profile=recorded_native_v2")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert!(
        human_results::read(&f.state, f.actor, &Page::default(), None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn dashboard_search_uses_retained_result_metadata_and_digest() {
    let (f, _, mut report) = prepare(true, true).await;
    report.conclusion = Label::new("example result").unwrap();
    let auth = context(&f).await;
    let receipt = results::record(&f.state, &auth, &report).await.unwrap();
    let app = aq_server::build_admin_router(f.state.clone());
    let response = app
        .oneshot(
            Request::get("/api/v1/search?q=example&types=result")
                .header("x-aq-dev-email", "owner@localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 262144).await.unwrap()).unwrap();
    let group = body["data"]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["type"] == "result")
        .unwrap();
    assert_eq!(group["hits"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(group["hits"][0]["title"], "example result");
    assert_eq!(group["hits"][0]["ref"]["id"], json!(report.report_id));
    assert_eq!(
        group["hits"][0]["ref"]["revision"],
        format!("sha256:{}", receipt.report_digest.as_str())
    );
    assert_eq!(
        group["hits"][0]["project"]["id"],
        json!(f.selection.lineage.project_id)
    );
    for excluded in [
        "execution_spec",
        "launch_manifest",
        "credentials",
        "source_receipt_ids",
    ] {
        assert!(!body.to_string().contains(excluded));
    }
}
async fn corrupt_report_encoding(pool: &sqlx::PgPool, report_id: Uuid) {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("ALTER TABLE profiled_result_reports DISABLE TRIGGER profiled_result_immutable")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE profiled_result_reports SET report_bytes=report_bytes||'\\x0a'::bytea, \
         report_digest=encode(sha256(report_bytes||'\\x0a'::bytea),'hex') WHERE report_id=$1",
    )
    .bind(report_id)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("ALTER TABLE profiled_result_reports ENABLE TRIGGER profiled_result_immutable")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn project_listing_isolates_an_unreadable_report_and_keeps_projects_apart() {
    let (f, _, report) = prepare(true, true).await;
    let auth = context(&f).await;
    let receipt = results::record(&f.state, &auth, &report).await.unwrap();
    let mut correction = report.clone();
    correction.report_id = Uuid::new_v4();
    correction.operation_id = Uuid::new_v4();
    correction.supersedes = Some(report.report_id);
    results::record(&f.state, &auth, &correction).await.unwrap();
    let project = f.selection.lineage.project_id;
    let page = human_results::read_project(&f.state, project, None, None, None)
        .await
        .unwrap();
    assert_eq!(page.items.len(), 2);
    assert!(!page.incomplete && page.unavailable.is_empty());
    // Another project sees nothing, and cannot probe an exact revision here.
    let other = Uuid::new_v4();
    let page = human_results::read_project(&f.state, other, None, None, None)
        .await
        .unwrap();
    assert!(page.items.is_empty() && !page.incomplete);
    assert!(
        human_results::read_project(
            &f.state,
            other,
            None,
            None,
            Some((report.report_id, receipt.report_digest.as_str()))
        )
        .await
        .is_err()
    );
    // The original's stored bytes stop being its canonical encoding, with the
    // row's digest kept equal to the new bytes (so the row stays valid for
    // `profiled_result_reports_check`): its validation refuses. The correction
    // still lists, the page says it is incomplete.
    let pool = f.db.pool().await;
    corrupt_report_encoding(&pool, report.report_id).await;
    let page = human_results::read_project(&f.state, project, None, None, None)
        .await
        .unwrap();
    assert!(page.incomplete);
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].report_id, correction.report_id);
    assert_eq!(page.unavailable.len(), 1);
    assert_eq!(page.unavailable[0].report_id, report.report_id);
    let (status, human) = get(&f, "/api/human/results").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(human["incomplete"], true);
    assert_eq!(human["items"].as_array().unwrap().len(), 1);
    // An exact read of the unreadable report still fails as a whole.
    assert!(
        human_results::read_project(
            &f.state,
            project,
            None,
            None,
            Some((report.report_id, receipt.report_digest.as_str()))
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn a_supervisor_reads_only_the_results_its_scope_covers() {
    let (f, _, report) = prepare(true, true).await;
    let auth = context(&f).await;
    let receipt = results::record(&f.state, &auth, &report).await.unwrap();
    let (own, other) = (f.selection.lineage.project_id, Uuid::new_v4());
    sqlx::query(
        "INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')",
    )
    .bind(other)
    .bind(json!({"name":"Other","enabled":true}))
    .execute(&f.db.pool().await)
    .await
    .unwrap();
    #[cfg(not(feature = "supervisor_full_access"))]
    let machine = aq_server::build_worker_router(f.state.clone());
    #[cfg(feature = "supervisor_full_access")]
    let machine = aq_server::build_worker_router_with_owner_app(
        f.state.clone(),
        aq_server::build_admin_router(f.state.clone()),
    );
    let supervisor = supervisor_token(&f.state, &f.db.pool().await, Some(own)).await;
    let foreign = supervisor_token(&f.state, &f.db.pool().await, Some(other)).await;
    let global = supervisor_token(&f.state, &f.db.pool().await, None).await;
    let detail = json!({"result_id":report.report_id,"revision":receipt.report_digest.as_str()});
    let mut exact = detail.clone();
    exact["profile"] = json!("recorded_native_v2");
    let results = [("result.show", exact), ("result.detail", detail)];
    let attempt = json!({"attempt_id":report.binding.attempt_id});
    let refused = |(status, body): (StatusCode, serde_json::Value)| {
        assert_eq!(body["error"], "supervisor_refused", "{body}");
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    };
    for (token, has_task_assessment) in [(&supervisor, false), (&global, true)] {
        for (name, params) in &results {
            let (status, detail) = supervised(&machine, token, name, params.clone()).await;
            assert_eq!(status, StatusCode::OK, "{name}: {detail}");
            let evidence = if *name == "result.show" {
                assert_eq!(detail["items"][0]["current_report_head"], true, "{detail}");
                &detail["items"][0]
            } else {
                &detail["data"]["revision"]
            };
            assert_eq!(evidence["report_id"], json!(report.report_id), "{detail}");
        }
        let (status, page) = supervised(&machine, token, "result.list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["items"][0]["report_id"], json!(report.report_id));
        let (status, view) = supervised(&machine, token, "attempt.show", attempt.clone()).await;
        assert_eq!(status, StatusCode::OK, "{view}");
        assert_eq!(view["attempt_id"], json!(report.binding.attempt_id));
        assert_eq!(
            view.get("task_assessment").is_some(),
            has_task_assessment,
            "{view}"
        );
    }
    let mut legacy = results[1].1.clone();
    for profile in [None, Some(human_results::COVERAGE)] {
        if let Some(profile) = profile {
            legacy["profile"] = json!(profile);
        }
        let (status, detail) =
            supervised(&machine, &supervisor, "result.show", legacy.clone()).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["coverage"], human_results::COVERAGE);
        assert_eq!(detail["items"][0]["report_id"], json!(report.report_id));
        assert!(detail["items"][0].get("origin").is_none(), "{detail}");
    }
    for (name, params) in results {
        refused(supervised(&machine, &foreign, name, params).await);
    }
    refused(supervised(&machine, &foreign, "attempt.show", attempt).await);
    refused(supervised(&machine, &foreign, "result.list", json!({"project_id":own})).await);
    let (status, page) = supervised(&machine, &foreign, "result.list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page["items"].as_array().unwrap().is_empty(), "{page}");
}

/// Task 0890c907-cb15-4970-91bc-20261210e032: a result delivery holds (here
/// `actorless_lineage`) is listed with the revision and repository that
/// `result.show` and `result.publication.redispatch` take, and `task_id`
/// narrows the listing to that task's results.
#[tokio::test]
async fn a_supervisor_lists_a_delivery_held_result_by_its_task() {
    let (f, _, report) = prepare(true, true).await;
    let auth = context(&f).await;
    let receipt = results::record(&f.state, &auth, &report).await.unwrap();
    let pool = f.db.pool().await;
    let (project, task) = (f.selection.lineage.project_id, f.selection.lineage.task_id);
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms)
         VALUES($1,$2,'held',$3,1)",
    )
    .bind(report.report_id)
    .bind(task)
    .bind(aq_delivery::result_guard::ACTORLESS_LINEAGE)
    .execute(&pool)
    .await
    .unwrap();
    #[cfg(not(feature = "supervisor_full_access"))]
    let machine = aq_server::build_worker_router(f.state.clone());
    #[cfg(feature = "supervisor_full_access")]
    let machine = aq_server::build_worker_router_with_owner_app(
        f.state.clone(),
        aq_server::build_admin_router(f.state.clone()),
    );
    let supervisor = supervisor_token(&f.state, &pool, Some(project)).await;
    let (status, page) = supervised(
        &machine,
        &supervisor,
        "result.list",
        json!({"project_id": project, "task_id": task}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let item = &page["items"][0];
    assert_eq!(item["report_id"], json!(report.report_id), "{page}");
    assert_eq!(item["task_id"], json!(task), "{page}");
    assert_eq!(item["revision"], receipt.report_digest.as_str(), "{page}");
    assert!(item["repository_id"].as_str().is_some(), "{page}");
    let exact = json!({"result_id": report.report_id, "revision": item["revision"]});
    let (status, shown) = supervised(&machine, &supervisor, "result.show", exact).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["items"][0]["repository_id"], item["repository_id"]);
    let other = json!({"project_id": project, "task_id": Uuid::new_v4()});
    let (status, page) = supervised(&machine, &supervisor, "result.list", other).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page["items"].as_array().unwrap().is_empty(), "{page}");
    let path = format!("/api/human/results?task_id={}", Uuid::nil());
    assert_eq!(get(&f, &path).await.0, StatusCode::BAD_REQUEST);
}

/// Holds `sql`'s row locks in its own transaction until `release` after `at`.
async fn hold(
    pool: &sqlx::PgPool,
    sql: String,
    at: tokio::time::Instant,
    release: u64,
) -> tokio::task::JoinHandle<()> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(&sql).execute(&mut *tx).await.unwrap();
    tokio::spawn(async move {
        tokio::time::sleep_until(at + std::time::Duration::from_millis(release)).await;
        tx.rollback().await.unwrap();
    })
}

/// Task 6a2d9e41: a project supervisor's `result.list` on its own project was
/// refused `identity_unavailable` ("result read unavailable"). That is the
/// route's 4 s bound: one listed report's load waited on rows other
/// transactions held, each wait under the 1 s lock timeout, together past 4 s,
/// and the whole page was dropped. The listing now ends at its own deadline
/// and names that report unavailable; another project stays refused.
#[tokio::test]
async fn a_project_supervisor_lists_its_results_while_a_report_load_is_slow() {
    let (f, _, report) = prepare(true, true).await;
    let auth = context(&f).await;
    results::record(&f.state, &auth, &report).await.unwrap();
    let (own, other) = (f.selection.lineage.project_id, Uuid::new_v4());
    sqlx::query(
        "INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')",
    )
    .bind(other)
    .bind(json!({"name":"Other","enabled":true}))
    .execute(&f.db.pool().await)
    .await
    .unwrap();
    #[cfg(not(feature = "supervisor_full_access"))]
    let machine = aq_server::build_worker_router(f.state.clone());
    #[cfg(feature = "supervisor_full_access")]
    let machine = aq_server::build_worker_router_with_owner_app(
        f.state.clone(),
        aq_server::build_admin_router(f.state.clone()),
    );
    let pool = f.db.pool().await;
    let supervisor = supervisor_token(&f.state, &pool, Some(own)).await;
    let foreign = supervisor_token(&f.state, &pool, Some(other)).await;
    let own_page = json!({"project_id": own});
    // Unhindered, the project supervisor reads its own project's result.
    let (status, page) = supervised(&machine, &supervisor, "result.list", own_page.clone()).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page["items"][0]["report_id"],
        json!(report.report_id),
        "{page}"
    );
    // The rows one report's load locks, in the order it locks them, each
    // released 900 ms after the previous one: every wait stays under the
    // 1 s lock timeout, and the load as a whole outlasts the 4 s read bound.
    let attempt = report.binding.attempt_id;
    let (node, artifact): (Uuid, Uuid) = sqlx::query_as(
        "SELECT node_id,outcome_artifact_id FROM profiled_result_reports WHERE report_id=$1",
    )
    .bind(report.report_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let rows = [
        format!("SELECT 1 FROM nodes WHERE id='{node}' FOR UPDATE"),
        format!("SELECT 1 FROM execution_attempts WHERE attempt_id='{attempt}' FOR UPDATE"),
        format!("SELECT 1 FROM profiled_authority_hot WHERE attempt_id='{attempt}' FOR UPDATE"),
        format!("SELECT 1 FROM profiled_launches WHERE attempt_id='{attempt}' FOR UPDATE"),
        format!("SELECT 1 FROM admission_artifacts WHERE artifact_id='{artifact}' FOR UPDATE"),
    ];
    let holding = sqlx::postgres::PgPoolOptions::new()
        .max_connections(8)
        .connect_with(f.db.options())
        .await
        .unwrap();
    let at = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
    let mut holders = Vec::new();
    for (n, sql) in (1..).zip(rows) {
        holders.push(hold(&holding, sql, at, 900 * n).await);
    }
    tokio::time::sleep_until(at).await;
    let started = std::time::Instant::now();
    let (status, page) = supervised(&machine, &supervisor, "result.list", own_page.clone()).await;
    let took = started.elapsed();
    for holder in holders {
        holder.await.unwrap();
    }
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(took < std::time::Duration::from_secs(4), "{took:?}");
    assert_eq!(
        page["coverage"],
        human_results::NATIVE_V2_COVERAGE,
        "{page}"
    );
    assert_eq!(page["incomplete"], true, "{page}");
    assert_eq!(
        page["unavailable"][0]["report_id"],
        json!(report.report_id),
        "{page}"
    );
    assert_eq!(
        page["unavailable"][0]["reason"], "temporarily_unavailable",
        "{page}"
    );
    // Once the rows are free the same read lists the report again.
    let (status, page) = supervised(&machine, &supervisor, "result.list", own_page.clone()).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page["items"][0]["report_id"],
        json!(report.report_id),
        "{page}"
    );
    // Another project's supervisor still cannot read this project's results.
    let (status, body) = supervised(&machine, &foreign, "result.list", own_page).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "supervisor_refused", "{body}");
    let (status, page) = supervised(&machine, &foreign, "result.list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page["items"].as_array().unwrap().is_empty(), "{page}");
}
