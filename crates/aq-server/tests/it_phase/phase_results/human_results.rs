// Actual SQL/router origins with synthetic fixture proof DTOs, not a harness run.
use crate::common::supervisor::{supervised, supervisor_token};
use aq_server::profiled_execution::human_results as api;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use tower::ServiceExt;

async fn get(f: &terminal::Prepared, path: &str) -> (StatusCode, Value) {
    get_state(f.c.env.env.state.clone(), path).await
}
async fn get_state(state: aq_server::AppState, path: &str) -> (StatusCode, Value) {
    let response = aq_server::build_admin_router(state)
        .oneshot(
            Request::builder()
                .uri(path)
                .header("x-aq-dev-email", "owner@localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    if status == StatusCode::OK {
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
    let bytes = to_bytes(response.into_body(), 262144).await.unwrap();
    let body = if status == StatusCode::OK {
        serde_json::from_slice(&bytes).unwrap()
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, body)
}
fn detail(report: &ResultReport, revision: &str, profile: bool) -> String {
    format!(
        "/api/human/results/{}/revisions/{revision}{}",
        report.report_id,
        if profile {
            "?profile=recorded_native_v2"
        } else {
            ""
        }
    )
}

fn assert_source_metadata(item: &Value, retained: &Value, report: &ResultReport) {
    assert_eq!(item["origin"], ORIGIN);
    assert_eq!(
        item["project_id"],
        retained["spec"]["lifecycle"]["project_id"]
    );
    assert_eq!(item["task_id"], retained["spec"]["task"]["task_id"]);
    assert_eq!(
        item["repository_id"],
        retained["spec"]["source"]["repository_id"]
    );
    assert_eq!(
        item["source_base"],
        retained["spec"]["source"]["resolved_object"]
    );
    assert_eq!(item["source_receipt_ids"], json!(report.source_receipt_ids));
    assert_eq!(item["pending_effect_ids"], json!(report.pending_effect_ids));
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
        assert!(item.get(forbidden).is_none(), "unexpected {forbidden}");
    }
}

async fn assert_unavailable_report(f: &terminal::Prepared, report_id: Uuid, reason: &str) {
    let (status, page) = get(f, "/api/human/results?profile=recorded_native_v2").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["incomplete"], true);
    assert_eq!(page["items"], serde_json::json!([]));
    assert_eq!(page["unavailable"][0]["report_id"], json!(report_id));
    assert_eq!(page["unavailable"][0]["reason"], reason);
}

async fn assert_paginated_sources(f: &terminal::Prepared, retained: &Value, report: &ResultReport) {
    let (status, first) = get(f, "/api/human/results?profile=recorded_native_v2&limit=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["coverage"], api::NATIVE_V2_COVERAGE);
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    let cursor = first["next_after"].as_str().unwrap();
    let (status, second) = get(
        f,
        &format!("/api/human/results?profile=recorded_native_v2&limit=1&after={cursor}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(second["next_after"].is_null());
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    assert!(
        first["items"][0]["report_id"].as_str().unwrap()
            < second["items"][0]["report_id"].as_str().unwrap()
    );
    for item in [&first["items"][0], &second["items"][0]] {
        assert_source_metadata(item, retained, report);
    }
}

#[tokio::test]
async fn a_project_supervisor_discovers_native_results_in_both_reads() {
    let (f, report) = Box::pin(ready()).await;
    let env = &f.c.env.env;
    let (state, pool) = (&env.state, &env.pool);
    let auth = terminal::auth(&f).await;
    let receipt = results::record(state, &auth, &report).await.unwrap();
    let (project, task): (Uuid, Uuid) =
        sqlx::query_as("SELECT project_id,task_id FROM result_revision_pins WHERE report_id=$1")
            .bind(report.report_id)
            .fetch_one(pool)
            .await
            .unwrap();
    let other = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')",
    )
    .bind(other)
    .bind(serde_json::json!({"name":"Other","enabled":true}))
    .execute(pool)
    .await
    .unwrap();
    #[cfg(not(feature = "supervisor_full_access"))]
    let app = aq_server::build_worker_router(state.clone());
    #[cfg(feature = "supervisor_full_access")]
    let app = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state.clone()),
    );
    let own = supervisor_token(state, pool, Some(project)).await;
    let foreign = supervisor_token(state, pool, Some(other)).await;
    let global = supervisor_token(state, pool, None).await;
    let (status, list) = supervised(&app, &own, "result.list", serde_json::json!({})).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["coverage"], api::NATIVE_V2_COVERAGE);
    assert_eq!(
        list["items"][0]["report_id"],
        serde_json::json!(report.report_id)
    );
    assert_eq!(list["items"][0]["origin"], ORIGIN);
    assert_eq!(list["items"][0]["revision"], receipt.report_digest.as_str());
    let exact =
        serde_json::json!({"result_id":report.report_id,"revision":receipt.report_digest.as_str()});
    let (status, found) = supervised(&app, &own, "result.show", exact.clone()).await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(
        found["items"][0]["report_id"],
        serde_json::json!(report.report_id)
    );
    assert_eq!(found["items"][0]["current_report_head"], true);
    assert_eq!(
        supervised(&app, &foreign, "result.show", exact.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    // A global supervisor reads a native report's revision without naming
    // the profile, as a project supervisor does.
    let (status, global_found) = supervised(&app, &global, "result.show", exact.clone()).await;
    assert_eq!(status, StatusCode::OK, "{global_found}");
    assert_eq!(
        global_found["items"][0]["report_id"],
        serde_json::json!(report.report_id)
    );
    let mut legacy = exact;
    legacy["profile"] = serde_json::json!("recorded_legacy_native_only");
    assert_eq!(
        supervised(&app, &own, "result.show", legacy).await.0,
        StatusCode::NOT_FOUND
    );
    let (status, legacy) = supervised(
        &app,
        &own,
        "result.list",
        serde_json::json!({"profile":"recorded_legacy_native_only"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{legacy}");
    assert_eq!(legacy["coverage"], api::COVERAGE);
    assert!(legacy["items"].as_array().unwrap().is_empty(), "{legacy}");
    let (status, defaults) = supervised(&app, &global, "result.list", serde_json::json!({})).await;
    assert_eq!(status, StatusCode::OK, "{defaults}");
    assert_eq!(defaults["coverage"], api::NATIVE_V2_COVERAGE);
    for params in [
        serde_json::json!({}),
        serde_json::json!({"scope":"project","project_id":project,"task_id":task}),
    ] {
        let (status, feed) = supervised(&app, &own, "result.feed", params).await;
        assert_eq!(status, StatusCode::OK, "{feed}");
        assert_eq!(
            feed["scope"]["project_id"],
            serde_json::json!(project),
            "{feed}"
        );
        assert_eq!(
            feed["data"]["items"][0]["revision"]["report_id"],
            serde_json::json!(report.report_id),
            "{feed}"
        );
    }
    let (status, refused) = supervised(
        &app,
        &foreign,
        "result.feed",
        serde_json::json!({"project_id":project}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refused["error"], "supervisor_refused");
    let (status, empty) = supervised(
        &app,
        &foreign,
        "result.feed",
        serde_json::json!({"task_id":task}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{empty}");
    assert_eq!(empty["data"]["items"], serde_json::json!([]), "{empty}");
}

/// Supervisor result reads in the forms supervisors send (task ea1d9c95):
/// `result.show` with and without the profile, a revision that is not the
/// report digest refused with the accepted form named, and `result.list` with
/// the feeds' `after "0"`, a limit above 25 and a limit of 20, by the result's
/// project supervisor, a second project's supervisor and the global one.
#[tokio::test]
async fn supervisor_result_reads_accept_the_forms_supervisors_send() {
    let (f, report) = Box::pin(ready()).await;
    let env = &f.c.env.env;
    let (state, pool) = (&env.state, &env.pool);
    let auth = terminal::auth(&f).await;
    let receipt = results::record(state, &auth, &report).await.unwrap();
    let project: Uuid =
        sqlx::query_scalar("SELECT project_id FROM result_revision_pins WHERE report_id=$1")
            .bind(report.report_id)
            .fetch_one(pool)
            .await
            .unwrap();
    let other = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')",
    )
    .bind(other)
    .bind(serde_json::json!({"name":"Second","enabled":true}))
    .execute(pool)
    .await
    .unwrap();
    #[cfg(not(feature = "supervisor_full_access"))]
    let app = aq_server::build_worker_router(state.clone());
    #[cfg(feature = "supervisor_full_access")]
    let app = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state.clone()),
    );
    let own = supervisor_token(state, pool, Some(project)).await;
    let second = supervisor_token(state, pool, Some(other)).await;
    let global = supervisor_token(state, pool, None).await;
    let digest = receipt.report_digest.as_str();
    for token in [&own, &global] {
        for profile in [None, Some("recorded_native_v2")] {
            let mut params = serde_json::json!({"project_id":project,"result_id":report.report_id,"revision":digest});
            if let Some(profile) = profile {
                params["profile"] = serde_json::json!(profile);
            }
            let (status, found) = supervised(&app, token, "result.show", params).await;
            assert_eq!(status, StatusCode::OK, "{profile:?} {found}");
            assert_eq!(found["items"][0]["report_id"], json!(report.report_id));
            assert_eq!(found["items"][0]["revision"], digest);
            // An ordinal or mis-shaped revision names the accepted form.
            for revision in ["1", "ABC", &digest.to_uppercase()] {
                let mut params = serde_json::json!({"project_id":project,"result_id":report.report_id,"revision":revision});
                if let Some(profile) = profile {
                    params["profile"] = serde_json::json!(profile);
                }
                let (status, refused) = supervised(&app, token, "result.show", params).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{revision} {refused}");
                let text = refused.to_string();
                assert!(text.contains("64 lowercase hex"), "{refused}");
                assert!(!text.contains("invalid result metadata query"), "{refused}");
            }
        }
        // An unknown well-formed revision is not found, not malformed.
        let unknown = "0".repeat(64);
        let (status, missing) = supervised(
            &app,
            token,
            "result.show",
            serde_json::json!({"project_id":project,"result_id":report.report_id,"revision":unknown}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    }
    let tokens = [own.as_str(), global.as_str()];
    for params in [
        serde_json::json!({"project_id":project,"after":"0","limit":50}),
        serde_json::json!({"project_id":project,"limit":20}),
        serde_json::json!({"project_id":project,"after":"0"}),
        serde_json::json!({"project_id":project,"limit":1}),
    ] {
        for token in tokens {
            let (status, list) = supervised(&app, token, "result.list", params.clone()).await;
            assert_eq!(status, StatusCode::OK, "{params} {list}");
            assert_eq!(list["coverage"], api::NATIVE_V2_COVERAGE, "{params} {list}");
            assert_eq!(list["items"][0]["report_id"], json!(report.report_id), "{list}");
            assert!(list.get("next_after").is_some(), "{list}");
        }
    }
    // A cursor after the only report is an empty last page.
    let after = serde_json::json!({"project_id":project,"after":report.report_id,"limit":20});
    for token in tokens {
        let (status, list) = supervised(&app, token, "result.list", after.clone()).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["items"], json!([]), "{list}");
        assert!(list["next_after"].is_null(), "{list}");
    }
    // A second project's supervisor pages its own project, not this one's.
    for params in [
        serde_json::json!({"project_id":other,"limit":20}),
        serde_json::json!({"project_id":other,"after":"0","limit":50}),
    ] {
        let (status, list) = supervised(&app, &second, "result.list", params.clone()).await;
        assert_eq!(status, StatusCode::OK, "{params} {list}");
        assert_eq!(list["items"], json!([]), "{list}");
        assert!(list.get("next_after").is_some(), "{list}");
    }
    let (status, refused) = supervised(
        &app,
        &second,
        "result.list",
        serde_json::json!({"project_id":project,"limit":20}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    // A cursor that is not a report UUID names the accepted form.
    let (status, refused) = supervised(
        &app,
        &own,
        "result.list",
        serde_json::json!({"project_id":project,"after":"1"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(refused.to_string().contains("next_after"), "{refused}");
}

#[tokio::test]
async fn opt_in_phase_metadata_fences_rebound_owner_after_common_lock_wait() {
    let (f, report) = Box::pin(ready()).await;
    let auth = terminal::auth(&f).await;
    let receipt = results::record(&f.c.env.env.state, &auth, &report)
        .await
        .unwrap();
    let pool = &f.c.env.env.pool;
    let (actor, email, issuer, subject): (Uuid, String, Option<String>, Option<String>) =
        sqlx::query_as("SELECT id,email,issuer,subject FROM users WHERE email='owner@localhost'")
            .fetch_one(pool)
            .await
            .unwrap();
    let before = invariant(&f).await;
    let mut held = pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *held)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR UPDATE")
        .bind(report.identity.node_id)
        .execute(&mut *held)
        .await
        .unwrap();
    let state = f.c.env.env.state.clone();
    let path = detail(&report, receipt.report_digest.as_str(), true);
    let request_path = path.clone();
    let reading = tokio::spawn(async move { get_state(state, &request_path).await });
    // The real common-owner lock wait proves HTTP authentication and the initial
    // full-principal observation happened before identity changes.
    tokio::time::timeout(std::time::Duration::from_millis(750), async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND $1=ANY(pg_blocking_pids(pid)))").bind(blocker).fetch_one(pool).await.unwrap();
            if blocked { break; }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }).await.unwrap();
    // Rebind then restore identical visible fields: xmin must fence this ABA,
    // even though role remains Owner and the final identity looks unchanged.
    sqlx::query(
        "UPDATE users SET email='rebound@localhost',issuer='rebound',subject='foreign' WHERE id=$1",
    )
    .bind(actor)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE users SET email=$2,issuer=$3,subject=$4 WHERE id=$1")
        .bind(actor)
        .bind(email)
        .bind(issuer)
        .bind(subject)
        .execute(pool)
        .await
        .unwrap();
    held.commit().await.unwrap();
    assert_eq!(reading.await.unwrap().0, StatusCode::FORBIDDEN);
    assert_eq!(
        get(&f, &path).await.0,
        StatusCode::OK,
        "fresh principal can read the same historical result"
    );
    assert_eq!(before, invariant(&f).await);
}
async fn assert_exact_report_head(f: &terminal::Prepared, path: &str, head_report_id: Uuid) {
    let (status, exact) = get(f, path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(exact["items"].as_array().unwrap().len(), 1);
    assert!(exact["next_after"].is_null());
    assert_eq!(exact["items"][0]["origin"], ORIGIN);
    assert_eq!(exact["items"][0]["current_report_head"], false);
    assert_eq!(exact["items"][0]["head_report_id"], json!(head_report_id));
}

async fn assert_result_query_filters(f: &terminal::Prepared, report: &ResultReport, path: &str) {
    assert_eq!(
        get(f, &detail(report, &"f".repeat(64), true)).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(f, &format!("{path}&project_id={}", Uuid::new_v4()))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(f, "/api/human/results?profile=unknown").await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get(f, "/api/human/results?profile=recorded_native_v2&unknown=1")
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let (_, scoped) = get(
        f,
        &format!(
            "/api/human/results?profile=recorded_native_v2&project_id={}",
            Uuid::new_v4()
        ),
    )
    .await;
    assert!(scoped["items"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn opt_in_phase_metadata_lists_exact_sources_heads_and_current_owner_only() {
    let (f, report) = Box::pin(ready()).await;
    let (status, empty) = get(&f, "/api/human/results?profile=recorded_native_v2").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["coverage"], api::NATIVE_V2_COVERAGE);
    assert!(empty["items"].as_array().unwrap().is_empty());
    let auth = terminal::auth(&f).await;
    let receipt = results::record(&f.c.env.env.state, &auth, &report)
        .await
        .unwrap();
    let mut correction = report.clone();
    correction.report_id = Uuid::new_v4();
    correction.operation_id = Uuid::new_v4();
    correction.supersedes = Some(report.report_id);
    correction.conclusion =
        Label::new("Corrected synthetic phase B1 claim; not accepted or settled").unwrap();
    results::record(&f.c.env.env.state, &auth, &correction)
        .await
        .unwrap();
    let invariants = invariant(&f).await;
    let retained = results::test_load_retained(&f.c.env.env.state, report.report_id)
        .await
        .unwrap();
    let (status, old) = get(&f, "/api/human/results").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(old["coverage"], api::COVERAGE);
    assert!(old["items"].as_array().unwrap().is_empty());
    assert_eq!(
        get(&f, &detail(&report, receipt.report_digest.as_str(), false))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_paginated_sources(&f, &retained, &report).await;
    let path = detail(&report, receipt.report_digest.as_str(), true);
    assert_exact_report_head(&f, &path, correction.report_id).await;
    assert_result_query_filters(&f, &report, &path).await;
    assert_eq!(
        invariants,
        invariant(&f).await,
        "human reads must not settle or release"
    );
    sqlx::query("UPDATE users SET role='viewer' WHERE email='owner@localhost'")
        .execute(&f.c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(get(&f, &path).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        get(&f, "/api/human/results?profile=recorded_native_v2")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}
async fn assert_terminal_qualification_fence(
    f: &terminal::Prepared,
    report: &ResultReport,
    path: &str,
) {
    let pool = &f.c.env.env.pool;
    let original: Value = sqlx::query_scalar(
        "SELECT phase_terminal_qualification FROM profiled_stopped_receipts WHERE attempt_id=$1",
    )
    .bind(report.binding.attempt_id)
    .fetch_one(pool)
    .await
    .unwrap();
    // Deliberate privileged disposable corruption: never a supported writer or proof.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("ALTER TABLE profiled_stopped_receipts DISABLE TRIGGER profiled_stopped_immutable")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_stopped_receipts SET phase_terminal_qualification=jsonb_set(phase_terminal_qualification,'{id}','\"aq.foreign-terminal/test\"'::jsonb) WHERE attempt_id=$1").bind(report.binding.attempt_id).execute(&mut *tx).await.unwrap();
    sqlx::query("ALTER TABLE profiled_stopped_receipts ENABLE TRIGGER profiled_stopped_immutable")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // The exact read keeps the origin fence as a refusal; a list isolates the
    // refused report in `unavailable` rather than failing every report.
    assert_eq!(get(f, path).await.0, StatusCode::CONFLICT);
    assert_unavailable_report(f, report.report_id, "refused").await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("ALTER TABLE profiled_stopped_receipts DISABLE TRIGGER profiled_stopped_immutable")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE profiled_stopped_receipts SET phase_terminal_qualification=$2 WHERE attempt_id=$1",
    )
    .bind(report.binding.attempt_id)
    .bind(original)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("ALTER TABLE profiled_stopped_receipts ENABLE TRIGGER profiled_stopped_immutable")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(get(f, path).await.0, StatusCode::OK);
}

async fn assert_result_origin_fence(f: &terminal::Prepared, report: &ResultReport, path: &str) {
    let pool = &f.c.env.env.pool;
    // Even a valid enum/fk shape cannot relabel the nominal issued family.
    let foreign = if ORIGIN == "phase_execution_v2" {
        "phase_refresh_execution_v1"
    } else {
        "phase_execution_v2"
    };
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("ALTER TABLE profiled_result_reports DISABLE TRIGGER profiled_result_immutable")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_result_reports SET result_origin_kind=$2 WHERE report_id=$1")
        .bind(report.report_id)
        .bind(foreign)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE profiled_result_reports ENABLE TRIGGER profiled_result_immutable")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(get(f, path).await.0, StatusCode::INTERNAL_SERVER_ERROR);
    // The exact read stays a refusal, but a list isolates the one bad report
    // and says so: the page is incomplete, not an error for every report.
    assert_unavailable_report(f, report.report_id, "validation_failed").await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("ALTER TABLE profiled_result_reports DISABLE TRIGGER profiled_result_immutable")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_result_reports SET result_origin_kind=$2 WHERE report_id=$1")
        .bind(report.report_id)
        .bind(ORIGIN)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE profiled_result_reports ENABLE TRIGGER profiled_result_immutable")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(get(f, path).await.0, StatusCode::OK);
}

#[tokio::test]
async fn opt_in_phase_metadata_refuses_changed_nominal_terminal_origin() {
    let (f, report) = Box::pin(ready()).await;
    let auth = terminal::auth(&f).await;
    let receipt = results::record(&f.c.env.env.state, &auth, &report)
        .await
        .unwrap();
    let path = detail(&report, receipt.report_digest.as_str(), true);
    assert_eq!(get(&f, &path).await.0, StatusCode::OK);
    assert_terminal_qualification_fence(&f, &report, &path).await;
    assert_result_origin_fence(&f, &report, &path).await;
}
#[tokio::test]
async fn phase_result_without_uploads_lists_an_empty_media_page() {
    // QA RA-03: media association was 404 for every phase-origin (MS1) result.
    use aq_server::result_media::{config::MediaConfig, runtime::Runtime};
    use std::os::unix::fs::PermissionsExt;
    let (f, report) = Box::pin(ready()).await;
    let auth = terminal::auth(&f).await;
    let receipt = results::record(&f.c.env.env.state, &auth, &report)
        .await
        .unwrap();
    let state = f.c.env.env.state.clone();
    let root = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let media = Runtime::start(
        state.clone(),
        &MediaConfig {
            root: root.path().into(),
            storage_id: Uuid::new_v4(),
            uploads_enabled: false,
        },
    )
    .await
    .unwrap();
    let app = aq_server::build_admin_router_with_optional_owners(
        state,
        None,
        None,
        None,
        Some(media.clone()),
    );
    let response = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "{}/media",
                    detail(&report, receipt.report_digest.as_str(), false)
                ))
                .header("x-aq-dev-email", "owner@localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let page: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 262144).await.unwrap()).unwrap();
    assert_eq!(page["items"], json!([]));
    assert_eq!(page["binding"]["report_id"], json!(report.report_id));
    assert_eq!(
        page["binding"]["report_revision"],
        receipt.report_digest.as_str()
    );
    assert_eq!(page["binding"]["coverage"], "recorded_legacy_native_only");
    media.shutdown().await.unwrap();
}
