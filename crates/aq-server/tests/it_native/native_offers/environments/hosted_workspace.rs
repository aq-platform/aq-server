use super::{
    super::git_grant::get_grant_with_history,
    super::handoff::{
        workspace_plan, workspace_poll_with_history, workspace_refused, workspace_successor,
        workspace_successor_with_history,
    },
    TEMPLATE, definition_of, on_web, ready, republish,
};
use crate::common::{
    native_offer::{self, Case},
    roles, selection,
};
use aq_project_policy::USE_WORKSPACE_DEFAULTS;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

const ENVIRONMENT: &str = "postgres17-canary@2";
const HOLD: &str = "hosted_workspace_capacity_unavailable";

#[test]
fn aq_server_is_opted_in_by_default() {
    let config: aq_project_policy::ProjectConfig =
        serde_json::from_value(json!({"worker_groups":{}})).unwrap();
    assert_eq!(
        config.hosted_git_postgres_projects,
        [uuid::uuid!("a22afccc-d61a-5f77-aef8-9fd73311c68a")]
    );
}

fn opt_in(c: &mut Case) {
    Arc::make_mut(&mut c.env.env.state.config)
        .projects
        .hosted_git_postgres_projects
        .push(c.env.lineage.project_id);
}

fn enroll(c: &mut Case) {
    let project = c.env.lineage.project_id;
    let config = Arc::make_mut(&mut c.env.env.state.config);
    config.delivery = Some(aq_delivery::github::DeliveryConfig {
        project_allowlist: [project].into(),
        git_http_socket: Some(c.env.env._dir.path().join("git-http.sock")),
        ..Default::default()
    });
}

async fn use_container(c: &Case) {
    roles::save(
        &c.env.env.pool,
        c.env.actor,
        aq_profiles::roles::Kind::Execution,
        "sandbox",
        &roles::execution(8192).replace("confinement: native", "confinement: container"),
    )
    .await;
}

async fn standard_worker() -> Case {
    let mut c = native_offer::setup_hosted_workspace().await;
    super::docker_local(&mut c).await;
    enroll(&mut c);
    use_container(&c).await;
    c
}

async fn setup() -> Case {
    let mut c = native_offer::setup_hosted_workspace().await;
    on_web(&mut c).await;
    opt_in(&mut c);
    enroll(&mut c);
    let env = &mut c.env.env;
    env.body["allowed_environments"] = json!([roles::ENVIRONMENT, ENVIRONMENT]);
    env.body["default_environment"] = json!(roles::ENVIRONMENT);
    let (status, body) = selection::call(
        &env.app,
        &selection::path(),
        Some(json!({"operation_id":Uuid::new_v4(),"expected_revision":4,"binding":env.body})),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    sqlx::query(
        "UPDATE environment_versions SET environment_id='postgres17-canary',version='2',
         provides='[\"postgres\"]',platform_text='PostgreSQL 17 sandbox'
         WHERE environment_id='example.web'",
    )
    .execute(&env.pool)
    .await
    .unwrap();
    use_container(&c).await;
    c
}

#[tokio::test]
async fn enrolled_docker_worker_gets_home_history_without_postgres_or_a_boot_mapping() {
    let mut c = standard_worker().await;
    let offer = workspace_successor_with_history(&mut c, true).await;
    assert!(offer.workspace_required);
    let native = &offer.native.offered.offer;
    assert_eq!(
        native.manifest.harness.environment.id.as_str(),
        roles::ENVIRONMENT
    );
    let attempt = native.binding.attempt_id;
    assert_eq!(
        workspace_plan(&c, attempt).await,
        json!({"workspaces":[],"read_only_git":true,"services":[]})
    );
    let (status, legacy) = get_grant_with_history(&c, &c.env.env.credential, attempt, false).await;
    assert_eq!(status, 200, "{legacy}");
    let (status, mut grant) =
        get_grant_with_history(&c, &c.env.env.credential, attempt, true).await;
    assert_eq!(status, 200, "{grant}");
    let fields = grant.as_object_mut().unwrap();
    assert_eq!(fields.remove("allow_merge"), Some(json!(true)));
    assert_eq!(fields.remove("optional_history"), Some(json!(true)));
    assert_eq!(fields.remove("branches"), Some(json!({})));
    assert_eq!(grant, legacy);

    c.request.operation_id = Uuid::new_v4();
    let old = workspace_poll_with_history(&c, false).await;
    assert_eq!(old["body"]["offers"], json!([]));
    let replay = workspace_successor_with_history(&mut c, true).await;
    assert_eq!(replay.native.offered.offer.binding.attempt_id, attempt);
    assert!(replay.workspace_required);
}

#[tokio::test]
async fn requested_branch_is_pinned_to_the_home_binding_and_fetch_is_scoped_to_the_offer() {
    use aq_delivery::main_sync::{self, MainSync};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let mut c = standard_worker().await;
    c.labels
        .lock()
        .unwrap()
        .push("git-branch:release/foo".into());
    let binding = &c.env.frozen.project.binding;
    let receipt = MainSync {
        schema_version: 1,
        project_id: c.env.lineage.project_id,
        repository_id: binding.repository_id,
        binding_generation: binding.repository_binding_generation,
        reference: "refs/heads/release/foo".into(),
        head: "b".repeat(40),
        retention_handle: Uuid::new_v4(),
        synced_at_ms: (c.env.env.state.clock)().timestamp_millis() as u64,
    };
    main_sync::record(&c.env.env.pool, &receipt, receipt.synced_at_ms)
        .await
        .unwrap();
    let offer = workspace_successor_with_history(&mut c, true).await;
    let attempt = offer.native.offered.offer.binding.attempt_id;

    // A later sync does not extend this attempt's grant.
    let next = MainSync {
        head: "c".repeat(40),
        retention_handle: Uuid::new_v4(),
        synced_at_ms: receipt.synced_at_ms + 1,
        ..receipt.clone()
    };
    main_sync::record(&c.env.env.pool, &next, next.synced_at_ms)
        .await
        .unwrap();
    let (status, grant) = get_grant_with_history(&c, &c.env.env.credential, attempt, true).await;
    assert_eq!(status, 200, "{grant}");
    assert_eq!(grant["optional_history"], false);
    assert_eq!(
        grant["branches"],
        json!({"requested/release/foo": {
            "head": receipt.head, "retention_handle": receipt.retention_handle
        }})
    );

    let request =
        axum::http::Request::post(format!("/v1/git/{}/git-upload-pack", receipt.repository_id))
            .header("authorization", format!("Bearer {}", c.env.env.credential))
            .header("AQ-Attempt", attempt.to_string())
            .header("AQ-Fetch-Retained", next.retention_handle.to_string())
            .body(axum::body::Body::empty())
            .unwrap();
    let response = aq_server::build_worker_router(c.env.env.state.clone())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let error: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(error["message"], "branch outside attempt grant");
}

#[tokio::test]
async fn home_history_respects_task_opt_out() {
    let mut c = standard_worker().await;
    *c.metadata.lock().unwrap() = json!({USE_WORKSPACE_DEFAULTS: false});
    assert!(
        !workspace_successor_with_history(&mut c, true)
            .await
            .workspace_required
    );
}

#[tokio::test]
async fn home_history_requires_delivery_enrollment() {
    let mut c = standard_worker().await;
    Arc::make_mut(&mut c.env.env.state.config).delivery = None;
    assert!(
        !workspace_successor_with_history(&mut c, true)
            .await
            .workspace_required
    );
}

#[tokio::test]
async fn home_history_does_not_change_native_workers() {
    let mut c = native_offer::setup().await;
    enroll(&mut c);
    assert!(
        !workspace_successor_with_history(&mut c, true)
            .await
            .workspace_required
    );
}

#[tokio::test]
async fn legacy_workspace_worker_gets_the_original_checkout() {
    let mut c = standard_worker().await;
    assert!(!workspace_successor(&mut c).await.workspace_required);
}

#[tokio::test]
async fn legacy_workspace_worker_skips_explicit_branch_requests_without_a_task_hold() {
    let mut c = standard_worker().await;
    c.labels.lock().unwrap().push("git-branch:main".into());
    assert_eq!(
        workspace_poll_with_history(&c, false).await["body"]["offers"],
        json!([])
    );
    native_offer::assembled(&c).await;
    let (offers, refusals): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM profiled_launches), (SELECT count(*) FROM task_offer_refusals)",
    )
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!((offers, refusals), (0, 0));

    let offer = workspace_successor_with_history(&mut c, true).await;
    let attempt = offer.native.offered.offer.binding.attempt_id;
    let (status, grant) = get_grant_with_history(&c, &c.env.env.credential, attempt, true).await;
    assert_eq!(status, 200, "{grant}");
    assert_eq!(grant["optional_history"], false);
}

#[tokio::test]
async fn home_history_does_not_change_legacy_polls() {
    let c = standard_worker().await;
    let (status, body) = native_offer::poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["body"]["offers"][0]
            .get("workspace_required")
            .is_none(),
        "{body}"
    );
}

#[tokio::test]
async fn a_project_default_seals_git_and_postgres_before_admission() {
    let mut c = setup().await;
    ready(&c, json!([TEMPLATE])).await;
    republish(&c).await;
    let offer = workspace_successor(&mut c).await;
    assert!(offer.workspace_required);
    assert_eq!(
        offer.native.offered.offer.manifest.harness.environment,
        definition_of(&c).await
    );
    let attempt = offer.native.offered.offer.binding.attempt_id;
    let plan = json!({"workspaces":[],"read_only_git":true,"services":[{"service":"postgres"}]});
    assert_eq!(workspace_plan(&c, attempt).await, plan);
    let needs: Value = sqlx::query_scalar(
        "SELECT scope->'task_needs' FROM task_workspace_offer_fences WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(needs, json!([{"service":"postgres"}]));
    let has_git: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM delivery_git_grants WHERE attempt_id=$1)")
            .bind(attempt)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert!(has_git);
    let replay = workspace_successor(&mut c).await;
    assert_eq!(replay.native.offered.offer.binding.attempt_id, attempt);
    assert_eq!(workspace_plan(&c, attempt).await, plan);
}

#[tokio::test]
async fn a_task_can_opt_out_of_the_project_workspace_default() {
    let mut c = native_offer::setup().await;
    opt_in(&mut c);
    *c.metadata.lock().unwrap() = json!({USE_WORKSPACE_DEFAULTS: false});
    let offer = workspace_successor(&mut c).await;
    assert!(!offer.workspace_required);
    assert_eq!(
        offer
            .native
            .offered
            .offer
            .manifest
            .harness
            .environment
            .id
            .as_str(),
        roles::ENVIRONMENT
    );
}

#[tokio::test]
async fn a_project_default_holds_without_same_boot_postgres_capacity() {
    let mut c = setup().await;
    ready(&c, json!([TEMPLATE])).await;
    republish(&c).await;
    // The exact definition is in the inventory, but the ready report is stale.
    sqlx::query("UPDATE environment_ready SET boot_id=$1")
        .bind(Uuid::new_v4())
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    let work = super::full_work(&c, c.env.lineage.task_id).await;
    assert_eq!(work["readiness"]["reasons"][0]["code"], HOLD, "{work}");
    let reason = workspace_refused(&mut c, HOLD).await;
    assert!(
        reason["message"]
            .as_str()
            .unwrap()
            .contains("PostgreSQL 17")
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM profiled_launches")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn ineligible_hosted_polls_preserve_missing_capability_until_review() {
    use super::needs;
    use aq_role_settings::refusals;
    use aq_server::{agent_access::human::placement::Sweep, stall::followthrough};
    use std::sync::atomic::Ordering;

    const MISSING: &str = "environment_missing_capability";
    let mut c = setup().await;
    let pool = c.env.env.pool.clone();
    let task = c.env.lineage.task_id;
    let (node, boot) = (c.request.identity.node_id, c.request.identity.boot_id);
    let clock = c.env.env.time.clone();
    let since = clock.load(Ordering::SeqCst);
    let mut sweep = Sweep::default();
    ready(&c, json!([TEMPLATE])).await;
    republish(&c).await;
    needs(&c, &["python"]);
    sweep.tick(&c.env.env.state).await.unwrap();
    let original = refusals::shown(&pool, task).await.unwrap();
    assert_eq!(original["code"], MISSING, "{original}");
    assert_eq!(original["missing"], json!(["python"]), "{original}");
    assert_eq!(original["recorded_at_ms"], since, "{original}");

    // The node polls without workspace bind paths: it is not admitted.
    let mut decisions = aq_server::test_support::scheduling_decisions(&mut c.env.env.state);
    for elapsed in [1_000, 2_000] {
        clock.store(since + elapsed, Ordering::SeqCst);
        c.request.operation_id = Uuid::new_v4();
        let (status, body) = native_offer::poll(&c).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["body"]["offers"], json!([]), "{body}");
        native_offer::assembled(&c).await;
        let work = super::full_work(&c, task).await;
        let reasons = work["readiness"]["reasons"].as_array().cloned();
        let reason = (reasons.into_iter().flatten().find(|r| r["code"] == MISSING))
            .unwrap_or_else(|| panic!("{work}"));
        let decision = (
            Some(task),
            "hosted_workspace_bind_paths_unadvertised".to_owned(),
        );
        assert!(decisions().contains(&decision));
        let persisted = refusals::shown(&pool, task).await;
        assert_eq!(persisted.as_ref(), Some(&original));
        assert_eq!(reason, original);
        sweep.tick(&c.env.env.state).await.unwrap();
    }

    // Review is due from the original observation even though the polls are newer.
    let due = since + 30 * 60_000 + 1;
    clock.store(due, Ordering::SeqCst);
    c.mode
        .store(native_offer::READY_WITHOUT_BLOCKERS, Ordering::SeqCst);
    crate::common::supervisor::session_token(&pool, None, due as u64 - 1).await;
    followthrough::sweep(&c.env.env.state, &axum::Router::new())
        .await
        .unwrap();
    let work = super::full_work(&c, task).await;
    let recovery = &work["readiness"]["recovery"];
    assert_eq!(recovery["owner"], "global_supervisor", "{work}");
    assert_eq!(recovery["action"], "verify_environment_and_worker");
    assert_eq!(
        chrono::DateTime::parse_from_rfc3339(recovery["blocked_since"].as_str().unwrap())
            .unwrap()
            .timestamp_millis(),
        since
    );
    assert!(recovery["next_check_at"].is_string(), "{work}");

    // The worker can serve the edited task once its runtime with bind paths
    // and current reports are available. Eligibility changes without another
    // offer poll.
    needs(&c, &[]);
    aq_machine_control::worker_runtime::observe(
        node,
        aq_machine_control::worker_runtime::Observed {
            boot,
            docker_local: true,
            container: true,
            workspace_bind_paths: true,
            observed_at_ms: due,
        },
    );
    let response = native_offer::post(
        &c.env.env.state,
        &c.env.env.credential,
        "/v1/worker/heartbeat",
        json!({"worker_version":"fixture","protocol_version":1})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(response.status(), 200);
    sqlx::query(
        "UPDATE intelligence_node_snapshots SET snapshot=snapshot ||
         jsonb_build_object('observed_at_ms',$2::bigint,'expires_at_ms',$2::bigint + 30000)
         WHERE node_id=$1",
    )
    .bind(node)
    .bind(due)
    .execute(&pool)
    .await
    .unwrap();
    sweep.tick(&c.env.env.state).await.unwrap();
    assert!(refusals::shown(&pool, task).await.is_none());
    let work = super::full_work(&c, task).await;
    assert_eq!(work["readiness"]["state"], "ready", "{work}");
}

const REPAIR: &str = include_str!("../../../../migrations/0296_hosted_postgres_identity.sql");
const IMAGE: &str = "sha256:c98986ae16192f8e74589c8e65b45542dc99c028cb5c0d346ab83377ac1d6629";
const REPAIRED: &str = "postgres17-canary@3";
const DESKTOP_PG: &str = aq_environments::hosted::DESKTOP_PG_ENVIRONMENT;

async fn setup_desktop_pg() -> Case {
    let mut c = setup().await;
    legacy_image(&c).await;
    reviewed_template(&c).await;
    sqlx::raw_sql(REPAIR)
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    approve_repaired(&mut c).await;
    ready(&c, json!([IMAGE])).await;
    republish(&c).await;
    c
}

fn desktop_pg_request(c: &Case) -> Value {
    json!({"operation_id":Uuid::new_v4(), "expected_revision":6,
        "node_id":c.request.identity.node_id, "boot_id":c.request.identity.boot_id})
}

async fn admit_desktop_pg(
    c: &Case,
    request: Value,
    actor: &str,
) -> (axum::http::StatusCode, Value) {
    let app = aq_server::build_admin_router(c.env.env.state.clone());
    selection::call(
        &app,
        &format!("{}/environments/desktop-pg", selection::path()),
        Some(request),
        actor,
    )
    .await
}

async fn bind_desktop_pg(c: &Case, revision: u64, add: bool) -> (axum::http::StatusCode, Value) {
    let mut binding = c.env.env.body.clone();
    if add {
        binding["allowed_environments"]
            .as_array_mut()
            .unwrap()
            .push(json!(DESKTOP_PG));
    }
    selection::call(
        &c.env.env.app,
        &selection::path(),
        Some(
            json!({"operation_id":Uuid::new_v4(), "expected_revision":revision, "binding":binding}),
        ),
        "owner@localhost",
    )
    .await
}

#[tokio::test]
async fn desktop_pg_admission_is_owner_scoped_and_immutable() {
    let c = setup_desktop_pg().await;
    let mut request = desktop_pg_request(&c);
    let publish = |r: Value| admit_desktop_pg(&c, r, "owner@localhost");
    let (status, body) = admit_desktop_pg(&c, request.clone(), "viewer@localhost").await;
    assert_eq!(status, 403, "{body}");
    let (status, body) = bind_desktop_pg(&c, 6, true).await;
    assert_eq!(status, 409, "{body}");
    for (field, wrong) in [
        ("boot_id", json!(Uuid::new_v4())),
        ("node_id", json!(Uuid::new_v4())),
        ("expected_revision", json!(5)),
    ] {
        let mut invalid = request.clone();
        invalid[field] = wrong;
        let (status, body) = publish(invalid).await;
        assert_eq!(status, 409, "{body}");
    }

    let pool = &c.env.env.pool;
    let mut occupied = definition_of(&c).await;
    occupied.version = aq_admission::Text::new("4").unwrap();
    let bytes = b"a previously retained version four definition";
    occupied.digest = aq_admission::Digest::of(bytes);
    let state = &c.env.env.state;
    use aq_server::profiled_execution::artifacts::{self, OwnerKind, Retain};
    artifacts::retain(
        state,
        Retain {
            artifact_id: Uuid::new_v4(),
            project_id: c.env.lineage.project_id,
            artifact: occupied,
            owner: OwnerKind::Catalog,
            kind: aq_admission::ArtifactKind::Definition,
            bytes,
            retain_until_ms: (state.clock)().timestamp_millis() as u64 + 60_000,
        },
    )
    .await
    .unwrap();
    let (status, body) = publish(request.clone()).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(
        body["message"],
        "desktop-pg environment version has a prior identity or approval"
    );
    assert_eq!(definition_of(&c).await.version.as_str(), "3");

    // An occupied catalog version is also a conflict, even with a new operation ID.
    sqlx::query(
        "INSERT INTO environment_versions(environment_id,version,template_digest,image)
        VALUES('postgres17-canary','4',$1,'registry.example/other@'||$1)",
    )
    .bind(TEMPLATE)
    .execute(pool)
    .await
    .unwrap();
    let original = definition_of(&c).await;
    request["operation_id"] = json!(Uuid::new_v4());
    let (status, body) = publish(request).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(
        body["message"],
        "desktop-pg environment version already exists"
    );
    assert_eq!(definition_of(&c).await, original);
}

#[tokio::test]
async fn desktop_pg_places_only_after_a_guarded_binding_and_fresh_exact_inventory() {
    let mut c = setup_desktop_pg().await;
    super::needs(&c, &["desktop-pg"]);
    let reason = workspace_refused(&mut c, "environment_missing_capability").await;
    assert_eq!(reason["environment"], REPAIRED);
    let req = desktop_pg_request(&c);
    let pool = c.env.env.pool.clone();
    let prior = sqlx::query_scalar::<_, Value>(
        "SELECT jsonb_agg(to_jsonb(v) ORDER BY version) FROM environment_versions v WHERE environment_id='postgres17-canary' AND version IN ('2','3')",
    );
    let before = prior.fetch_one(&pool).await.unwrap();
    let (status, receipt) = admit_desktop_pg(&c, req.clone(), "owner@localhost").await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["environment"], DESKTOP_PG);
    assert_eq!(receipt["identity"]["actor_id"], json!(c.env.actor));
    workspace_refused(&mut c, "environment_missing_capability").await;
    let v4 = definition_of(&c).await;
    assert_eq!(v4.version.as_str(), "4");
    let catalog = aq_server::profiled_execution::definitions::catalog(&c.env.env.state, &pool)
        .await
        .unwrap();
    let unrelated = Uuid::new_v4();
    assert!(
        catalog
            .admitted_for_node(unrelated)
            .iter()
            .all(|e| e.version != "4")
    );
    assert_eq!(catalog.provides("postgres17-canary"), ["postgres"]);
    assert_eq!(catalog.provides(DESKTOP_PG), ["desktop-pg", "postgres"]);
    let (status, body) = bind_desktop_pg(&c, 6, true).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["record"]["binding"]["allowed_environments"],
        json!([roles::ENVIRONMENT, REPAIRED, DESKTOP_PG])
    );
    let binding: aq_project_policy::ProjectBinding =
        serde_json::from_value(body["record"]["binding"].clone()).unwrap();
    assert!(!catalog.allows(unrelated, &binding, DESKTOP_PG, &v4));
    let mut other_project = binding.clone();
    other_project.project_id = Uuid::new_v4();
    assert!(!catalog.allows(c.env.env.node, &other_project, DESKTOP_PG, &v4));
    drop(catalog);
    let replay = admit_desktop_pg(&c, req.clone(), "owner@localhost").await;
    assert_eq!(replay, (status, receipt));
    let mut changed = req;
    changed["expected_revision"] = json!(7);
    let (status, body) = admit_desktop_pg(&c, changed, "owner@localhost").await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(before, sqlx::query_scalar::<_, Value>(
        "SELECT jsonb_agg(to_jsonb(v) ORDER BY version) FROM environment_versions v WHERE environment_id='postgres17-canary' AND version IN ('2','3')",
    ).fetch_one(&pool).await.unwrap());

    let (status, body) = bind_desktop_pg(&c, 7, false).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(definition_of(&c).await, v4);
    workspace_refused(&mut c, "environment_missing_capability").await;
    let (status, body) = bind_desktop_pg(&c, 8, true).await;
    assert_eq!(status, 200, "{body}");

    // A ready digest without the corresponding current inventory is insufficient.
    workspace_refused(&mut c, HOLD).await;
    let listed = republish(&c).await;
    assert!(listed.iter().any(|h| h.environment.version.as_str() == "3"));
    let good = listed.iter().find(|h| h.environment == v4).unwrap();
    let mut wrong = listed.clone();
    wrong
        .iter_mut()
        .filter(|h| h.environment == v4)
        .for_each(|h| h.environment.digest = aq_admission::Digest::of(b"wrong definition"));
    sqlx::query(
        "UPDATE intelligence_node_snapshots SET snapshot=jsonb_set(snapshot,'{harnesses}',$1)",
    )
    .bind(json!(wrong))
    .execute(&pool)
    .await
    .unwrap();
    workspace_refused(&mut c, HOLD).await;
    let now = (c.env.env.state.clock)().timestamp_millis();
    sqlx::query("UPDATE intelligence_node_snapshots SET snapshot=jsonb_set(jsonb_set(snapshot,'{harnesses}',$1),'{expires_at_ms}',to_jsonb($2::bigint))")
        .bind(json!(listed)).bind(now).execute(&pool).await.unwrap();
    let work = super::full_work(&c, c.env.lineage.task_id).await;
    assert_eq!(work["readiness"]["reasons"][0]["code"], HOLD, "{work}");
    sqlx::query("UPDATE intelligence_node_snapshots SET snapshot=jsonb_set(snapshot,'{expires_at_ms}',to_jsonb($1::bigint))")
        .bind(now + 30_000).execute(&pool).await.unwrap();
    let offer = workspace_successor(&mut c).await;
    assert_eq!(offer.native.offered.offer.manifest.harness.environment, v4);
    assert_eq!(
        offer.native.offered.offer.manifest.harness.adapter,
        good.adapter
    );
    let attempt = offer.native.offered.offer.binding.attempt_id;
    assert_eq!(
        workspace_plan(&c, attempt).await,
        json!({"workspaces":[],"read_only_git":true,"services":[{"service":"postgres"}]})
    );

    // The owner can roll back only after current offers and attempts clear.
    let (status, body) = bind_desktop_pg(&c, 9, false).await;
    assert_eq!(status, 409, "{body}");
    let replay = workspace_successor(&mut c).await;
    assert_eq!(replay.native.offered.offer.binding.attempt_id, attempt);
}

async fn legacy_image(c: &Case) -> Uuid {
    use aq_admission::{ArtifactKind, Digest};
    use aq_server::profiled_execution::artifacts::{self, OwnerKind, Retain};

    let state = &c.env.env.state;
    let mut artifact = definition_of(c).await;
    let bytes = b"old PostgreSQL boot image";
    artifact.digest = Digest::of(bytes);
    let id = Uuid::new_v4();
    artifacts::retain(
        state,
        Retain {
            artifact_id: id,
            project_id: c.env.lineage.project_id,
            owner: OwnerKind::Catalog,
            artifact,
            kind: ArtifactKind::Definition,
            bytes,
            retain_until_ms: (state.clock)().timestamp_millis() as u64 + 60_000,
        },
    )
    .await
    .unwrap();
    id
}

async fn reviewed_template(c: &Case) {
    sqlx::query(
        "UPDATE environment_versions SET template_digest=$1,image='registry.example/pg@'||$1
         WHERE environment_id='postgres17-canary' AND version='2'",
    )
    .bind(IMAGE)
    .execute(&c.env.env.pool)
    .await
    .unwrap();
}

async fn approve_repaired(c: &mut Case) {
    let env = &mut c.env.env;
    env.body["allowed_environments"] = json!([roles::ENVIRONMENT, REPAIRED]);
    let (status, body) = selection::call(
        &env.app,
        &selection::path(),
        Some(json!({"operation_id":Uuid::new_v4(),"expected_revision":5,"binding":env.body})),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn approved_version_three_cannot_substitute_a_different_definition() {
    let mut c = setup().await;
    let _ = legacy_image(&c).await;
    reviewed_template(&c).await;
    let pool = &c.env.env.pool;
    sqlx::raw_sql(REPAIR).execute(pool).await.unwrap();
    // The image digest, owning project, harness and boot still match. An
    // unrelated definition with different instructions must not be accepted.
    sqlx::query(
        "UPDATE environment_versions SET platform_text='different environment'
        WHERE environment_id='postgres17-canary' AND version='3'",
    )
    .execute(pool)
    .await
    .unwrap();
    ready(&c, json!([IMAGE])).await;
    let listed = republish(&c).await;
    let v3 = definition_of(&c).await;
    assert_eq!(v3.version.as_str(), "3");
    assert!(listed.iter().any(|entry| entry.environment == v3));
    approve_repaired(&mut c).await;
    workspace_refused(&mut c, HOLD).await;
    assert_eq!(c.export_journal.counts(), (0, 0, 0));
}

#[tokio::test]
async fn another_projects_environment_is_not_a_hosted_workspace() {
    let mut c = setup().await;
    sqlx::query(
        "UPDATE environment_versions SET project_id=$1
        WHERE environment_id='postgres17-canary' AND version='2'",
    )
    .bind(Uuid::new_v4())
    .execute(&c.env.env.pool)
    .await
    .unwrap();
    ready(&c, json!([TEMPLATE])).await;
    republish(&c).await;
    workspace_refused(&mut c, HOLD).await;
    assert_eq!(c.export_journal.counts(), (0, 0, 0));
}

#[tokio::test]
async fn conflicting_definition_needs_owner_approval_of_the_repaired_version() {
    let mut c = setup().await;
    let retained = legacy_image(&c).await;
    reviewed_template(&c).await;
    let v2 = definition_of(&c).await;
    ready(&c, json!([IMAGE])).await;
    republish(&c).await;
    let mut reasons = aq_server::test_support::scheduling_decisions(&mut c.env.env.state);
    let conflict = "hosted_environment_identity_conflict";
    let reason = workspace_refused(&mut c, conflict).await;
    assert_eq!(reason["environment"], ENVIRONMENT);
    assert!(
        reason["message"]
            .as_str()
            .unwrap()
            .contains("different environment definition")
    );
    assert!(reasons().contains(&(Some(c.env.lineage.task_id), conflict.to_string())));

    let pool = c.env.env.pool.clone();
    sqlx::raw_sql(REPAIR).execute(&pool).await.unwrap();
    let v3 = definition_of(&c).await;
    assert_eq!(v3.version.as_str(), "3");
    assert_eq!(v3.digest, v2.digest);
    assert_eq!(v3.id, v2.id);
    republish(&c).await;
    // Migration does not approve another environment on the owner's behalf.
    workspace_refused(&mut c, conflict).await;
    assert_eq!(c.export_journal.counts(), (0, 0, 0));
    approve_repaired(&mut c).await;
    let offer = workspace_successor(&mut c).await;
    let manifest = &offer.native.offered.offer.manifest;
    assert_eq!(manifest.harness.environment, v3);
    assert!(
        manifest
            .harness
            .adapter
            .version
            .as_str()
            .ends_with("+postgres17-canary@3")
    );
    assert_eq!(
        workspace_plan(&c, offer.native.offered.offer.binding.attempt_id).await,
        json!({"workspaces":[],"read_only_git":true,"services":[{"service":"postgres"}]})
    );
    let mut tx = pool.begin().await.unwrap();
    let original = aq_server::profiled_execution::artifacts::load_locked(&mut tx, retained)
        .await
        .unwrap();
    assert_eq!(original.bytes, b"old PostgreSQL boot image");
    assert_eq!(original.descriptor.artifact.version.as_str(), "2");
}

#[tokio::test]
async fn repair_skips_unaffected_and_preexisting_versions() {
    let c = setup().await;
    let pool = &c.env.env.pool;
    let _ = legacy_image(&c).await;
    sqlx::raw_sql(REPAIR).execute(pool).await.unwrap();
    assert_eq!(definition_of(&c).await.version.as_str(), "2");
    reviewed_template(&c).await;
    sqlx::query(
        "INSERT INTO environment_versions(environment_id,version,template_digest,image)
        VALUES('postgres17-canary','3',$1,'registry.example/other@'||$1)",
    )
    .bind(TEMPLATE)
    .execute(pool)
    .await
    .unwrap();
    let prior = definition_of(&c).await;
    assert_eq!(prior.version.as_str(), "3");
    sqlx::raw_sql(REPAIR).execute(pool).await.unwrap();
    assert_eq!(definition_of(&c).await, prior);
}

#[tokio::test]
async fn a_ready_postgres_template_does_not_supply_missing_route_tools_or_harnesses() {
    let c = setup().await;
    ready(&c, json!([TEMPLATE])).await;
    republish(&c).await;
    sqlx::query("UPDATE routing_state SET enabled=true WHERE singleton")
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    for (defaults, harness, expected) in [
        (false, roles::HARNESS, "route_tool_unavailable"),
        (true, "codex", "harness_unavailable"),
    ] {
        *c.metadata.lock().unwrap() = json!({
            USE_WORKSPACE_DEFAULTS: defaults,
            "aq:route":{"c":"standard-high","s":"owner","i":"any","n":1,"l":null,"d":null,
                "h":[harness],"balancing":{"required_harnesses":[harness],
                "qualification":{"risk":"low","locality":"balanced","capabilities":["postgres_17"]}}}
        });
        let work = super::full_work(&c, c.env.lineage.task_id).await;
        assert_eq!(
            work["readiness"]["reasons"][0]["code"], expected,
            "{}",
            work["readiness"]
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM profiled_launches")
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap(),
        0
    );
}

/// `task.admission.inspect` as the owner reads it, checked against human-graph-1.
async fn inspect(c: &Case) -> Value {
    use http_body_util::BodyExt;
    use std::sync::atomic::Ordering;
    use tower::ServiceExt;
    let (project, task) = (c.env.lineage.project_id, c.env.lineage.task_id);
    let state = &c.env.env.state;
    let mode = c
        .mode
        .swap(native_offer::READY_WITHOUT_BLOCKERS, Ordering::SeqCst);
    let response = aq_server::agent_access::human::routes(state)
        .with_state(state.clone())
        .oneshot(
            axum::http::Request::get(format!(
                "/api/human/projects/{project}/tasks/{task}/admission"
            ))
            .header("x-aq-dev-email", "owner@localhost")
            .body(axum::body::Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    c.mode.store(mode, Ordering::SeqCst);
    let status = response.status();
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(status, 200, "{body}");
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../../../protocol/human-graph/v1/schema.json"
    ))
    .unwrap();
    assert!(aq_agent_api::check(&schema, &schema, &body), "{body}");
    body["data"].clone()
}

/// The hosted workspace evidence of the case's node.
fn hosted_node(inspection: &Value, c: &Case) -> Value {
    let node = c.request.identity.node_id;
    inspection["hosted_workspace"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == json!(node))
        .unwrap_or_else(|| panic!("{inspection}"))
        .clone()
}

fn component(node: &Value, name: &str) -> Value {
    let mut found = node["components"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["component"] == name)
        .unwrap_or_else(|| panic!("{node}"))
        .clone();
    found.as_object_mut().unwrap().remove("observed_at_ms");
    found
}

fn hosted_exclusion(missing: &[&str]) -> Value {
    json!({"state":"excluded","reason":{"code":"hosted_workspace_unavailable","missing":missing}})
}

#[tokio::test]
async fn admission_inspection_names_each_hosted_component_and_admits_a_ready_node() {
    let mut c = setup().await;
    ready(&c, json!([TEMPLATE])).await;
    republish(&c).await;
    let boot = c.request.identity.boot_id;

    // No poll on this boot yet: the runtime evidence is unavailable.
    let before = inspect(&c).await;
    let hosted = &before["hosted_workspace"];
    assert_eq!(hosted["environment"], ENVIRONMENT);
    assert_eq!(
        hosted["git_home"],
        json!({"component":"git_home","state":"ready"})
    );
    let node = hosted_node(&before, &c);
    assert_eq!(node["boot_id"], json!(boot), "{node}");
    assert_eq!(node["fresh"], true, "{node}");
    assert!(node["inventory_expires_at_ms"].as_i64() > node["inventory_observed_at_ms"].as_i64());
    for ready in ["inventory", "postgres_template"] {
        assert_eq!(
            component(&node, ready),
            json!({"component":ready,"state":"ready"})
        );
    }
    assert_eq!(
        component(&node, "docker_local_bind_paths"),
        json!({"component":"docker_local_bind_paths","state":"unavailable",
            "evidence":"no_poll_on_current_boot"})
    );
    assert_eq!(node["admitted"], false);
    assert_eq!(
        before["admission"],
        hosted_exclusion(&["docker_local_bind_paths"])
    );

    // The node polls with its DockerLocal runtime and bind paths.
    workspace_successor(&mut c).await;
    let after = inspect(&c).await;
    let node = hosted_node(&after, &c);
    assert_eq!(node["admitted"], true, "{node}");
    assert_eq!(
        component(&node, "docker_local_bind_paths"),
        json!({"component":"docker_local_bind_paths","state":"ready"})
    );
    assert_ne!(
        after["admission"]["reason"]["code"],
        "hosted_workspace_unavailable"
    );
}

#[tokio::test]
async fn missing_git_home_is_reported_and_admits_no_node() {
    let mut c = setup().await;
    ready(&c, json!([TEMPLATE])).await;
    republish(&c).await;
    Arc::make_mut(&mut c.env.env.state.config)
        .delivery
        .as_mut()
        .unwrap()
        .git_http_socket = None;
    workspace_refused(&mut c, HOLD).await;
    let inspection = inspect(&c).await;
    assert_eq!(
        inspection["hosted_workspace"]["git_home"],
        json!({"component":"git_home","state":"unavailable","evidence":"git_http_unconfigured"})
    );
    assert_eq!(inspection["admission"], hosted_exclusion(&["git_home"]));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_attempts")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "no offer without Git Home");
}

#[tokio::test]
async fn a_bind_pathless_docker_local_node_is_not_admitted() {
    let mut c = setup().await;
    ready(&c, json!([TEMPLATE])).await;
    republish(&c).await;
    // The current boot polls without workspace bind paths.
    c.request.operation_id = Uuid::new_v4();
    let (status, body) = native_offer::poll(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["body"]["offers"], json!([]), "{body}");
    native_offer::assembled(&c).await;
    let inspection = inspect(&c).await;
    let node = hosted_node(&inspection, &c);
    assert_eq!(
        component(&node, "docker_local_bind_paths"),
        json!({"component":"docker_local_bind_paths","state":"excluded",
            "evidence":"workspace_bind_paths_unadvertised"})
    );
    assert_eq!(node["admitted"], false);
    assert_eq!(
        inspection["admission"],
        hosted_exclusion(&["docker_local_bind_paths"])
    );
}

#[tokio::test]
async fn a_postgres_template_not_ready_on_the_current_boot_admits_no_node() {
    let mut c = setup().await;
    ready(&c, json!([TEMPLATE])).await;
    republish(&c).await;
    // The exact definition is listed, but its template is ready on another boot.
    sqlx::query("UPDATE environment_ready SET boot_id=$1")
        .bind(Uuid::new_v4())
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    workspace_refused(&mut c, HOLD).await;
    let inspection = inspect(&c).await;
    let node = hosted_node(&inspection, &c);
    assert_eq!(
        component(&node, "postgres_template"),
        json!({"component":"postgres_template","state":"excluded",
            "evidence":"template_not_ready_on_boot"})
    );
    for ready in ["inventory", "docker_local_bind_paths"] {
        assert_eq!(component(&node, ready)["state"], "ready", "{node}");
    }
    assert_eq!(node["admitted"], false);
    assert_eq!(
        inspection["admission"],
        hosted_exclusion(&["postgres_template"])
    );
}

/// Posts the case's poll with workspace bind paths, as the node's slots and
/// its presence keepalive do: (status, Retry-After, body).
async fn post_workspace_poll(c: &Case) -> (u16, Option<String>, Value) {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let request = axum::http::Request::post("/v1/worker/profiled/poll")
        .header("authorization", format!("Bearer {}", c.env.env.credential))
        .header("content-type", "application/json")
        .header("AQ-Workspace-Expansion", "1")
        .body(axum::body::Body::from(
            serde_json::to_vec(&c.request).unwrap(),
        ))
        .unwrap();
    let response = aq_server::build_worker_router(c.env.env.state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status().as_u16();
    let after = response.headers().get("retry-after");
    let after = after.map(|v| v.to_str().unwrap().to_owned());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        after,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Task 5753153e (node ce69353e): with the server's database busy the node's
/// polls were refused with 503 `database_busy`, and afterwards its slots were
/// busy, so it polled with zero slots (its presence keepalive does so to keep
/// `docker_local_bind_paths` fresh). Only a poll that reached offer assembly
/// recorded that evidence, so it stayed `poll_stale` until a restart. Refused
/// polls leave the last good evidence as it was; the first answered poll on
/// the boot renews it, and the slots the node advertises are reported again.
#[tokio::test]
async fn an_answered_poll_after_database_busy_refusals_clears_poll_stale() {
    use aq_machine_control::worker_runtime;
    let mut c = setup().await;
    ready(&c, json!([TEMPLATE])).await;
    republish(&c).await;
    let node = c.request.identity.node_id;
    let configured = c.request.available.slots;
    assert!(configured > 0);
    let docker = |inspection: &Value, c: &Case| {
        component(&hosted_node(inspection, c), "docker_local_bind_paths")
    };
    let ready_evidence = json!({"component":"docker_local_bind_paths","state":"ready"});
    let stale = json!({"component":"docker_local_bind_paths","state":"unavailable",
        "evidence":"poll_stale"});

    // A full poll records the DockerLocal runtime with bind paths, and the
    // slot takes the offer.
    workspace_successor(&mut c).await;
    assert_eq!(docker(&inspect(&c).await, &c), ready_evidence);

    // That full poll is now older than the online window.
    let window_ms = 1000 * c.env.env.state.config.workers.offline_after_secs as i64;
    let last = worker_runtime::recall(node).unwrap();
    let aged = last.observed_at_ms - window_ms - 1_000;
    worker_runtime::observe(
        node,
        worker_runtime::Observed {
            observed_at_ms: aged,
            ..last
        },
    );
    assert_eq!(docker(&inspect(&c).await, &c), stale);

    // The database is busy: a revocation-style lock on the node row makes each
    // poll's node check time out, a retryable 503 that records nothing.
    c.request.available.slots = 0;
    for _ in 0..2 {
        let mut held = c.env.env.pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM nodes WHERE id=$1 FOR UPDATE")
            .bind(node)
            .execute(&mut *held)
            .await
            .unwrap();
        c.request.operation_id = Uuid::new_v4();
        let (status, after, body) = post_workspace_poll(&c).await;
        assert_eq!((status, after.as_deref()), (503, Some("1")), "{body}");
        assert_eq!(body["error"], "overloaded", "{body}");
        held.rollback().await.unwrap();
    }
    assert_eq!(worker_runtime::recall(node).unwrap().observed_at_ms, aged);
    assert_eq!(docker(&inspect(&c).await, &c), stale);

    // The database is available again. The node's slot is still busy, and
    // its first answered zero-slot poll clears `poll_stale` without a restart.
    c.request.operation_id = Uuid::new_v4();
    let (status, _, body) = post_workspace_poll(&c).await;
    assert_eq!(status, 200, "{body}");
    let inspection = inspect(&c).await;
    assert_eq!(docker(&inspection, &c), ready_evidence);
    assert_eq!(hosted_node(&inspection, &c)["available_slots"], 0);

    // The slot is free again: the node offers its configured slots, and the
    // inspection reports them.
    c.request.available.slots = configured;
    c.request.operation_id = Uuid::new_v4();
    let (status, _, body) = post_workspace_poll(&c).await;
    assert_eq!(status, 200, "{body}");
    native_offer::assembled(&c).await;
    let inspection = inspect(&c).await;
    assert_eq!(docker(&inspection, &c), ready_evidence);
    assert_eq!(
        hosted_node(&inspection, &c)["available_slots"],
        json!(configured)
    );
}

/// A second node eligible for the project with every hosted component
/// ready: its registered boot, fresh inventory listing the admitted
/// definition, the template ready on that boot, and a DockerLocal poll with
/// bind paths and `slots` idle.
/// It never polls here; it is the fleet evidence a poll of the case's node
/// sees.
async fn admitted_peer(c: &mut Case, slots: u32) -> (Uuid, Uuid) {
    use aq_machine_control::worker_runtime;
    let (node, peer, boot) = (c.env.env.node, Uuid::new_v4(), Uuid::new_v4());
    let mut tx = c.env.env.pool.begin().await.unwrap();
    // Synthetic rows in this disposable database, written past the guards.
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    for statement in [
        "INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at,last_seen_at)
         SELECT $2,name||'-peer',credential_hash||'-peer',worker_version,protocol_version,enrolled_at,last_seen_at
         FROM nodes WHERE id=$1",
        "INSERT INTO execution_nodes(node_id,state)
         SELECT $2,jsonb_set(jsonb_set(state,'{identity,boot_id}',to_jsonb($3::text)),
                             '{identity,node_id}',to_jsonb($2::text))
         FROM execution_nodes WHERE node_id=$1",
        "INSERT INTO intelligence_node_snapshots(node_id,boot_id,sequence,revision,snapshot)
         SELECT $2,$3,sequence,revision,jsonb_set(jsonb_set(snapshot,'{target,boot_id}',to_jsonb($3::text)),
                                                  '{target,node_id}',to_jsonb($2::text))
         FROM intelligence_node_snapshots WHERE node_id=$1",
        "INSERT INTO environment_ready(node_id,digests,reported_at,boot_id)
         SELECT $2,digests,reported_at,$3 FROM environment_ready WHERE node_id=$1",
    ] {
        let done = sqlx::query(statement)
            .bind(node)
            .bind(peer)
            .bind(boot)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(done.rows_affected(), 1, "{statement}");
    }
    tx.commit().await.unwrap();
    let config = Arc::make_mut(&mut c.env.env.state.config);
    for members in config.projects.worker_groups.values_mut() {
        if members.contains(&node) {
            members.push(peer);
        }
    }
    let now = (c.env.env.state.clock)().timestamp_millis();
    worker_runtime::observe(
        peer,
        worker_runtime::Observed {
            boot,
            docker_local: true,
            container: true,
            workspace_bind_paths: true,
            observed_at_ms: now,
        },
    );
    peer_polled(peer, boot, slots, now);
    (peer, boot)
}

fn peer_polled(peer: Uuid, boot: Uuid, available: u32, at: i64) {
    use aq_machine_control::worker_runtime;
    let slot = 1;
    worker_runtime::polled(
        peer,
        worker_runtime::SlotPoll {
            boot,
            slot,
            available,
            observed_at_ms: at,
        },
    );
}

fn node_evidence(inspection: &Value, node: Uuid) -> Value {
    inspection["hosted_workspace"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == json!(node))
        .unwrap_or_else(|| panic!("{node} not inspected: {inspection}"))
        .clone()
}

/// Incident 2026-12-18 (task 78f5c4e8): an authorized retry was held with
/// `hosted_workspace_capacity_unavailable` while inspection showed admitted
/// nodes. A retry has attempt history, so the poll of any node lacking a
/// hosted component recorded the task-wide hold, although another node was
/// admitted. A node-local shortfall now leaves the task to the admitted
/// node and names its cause in the poll decision. The hold is still
/// recorded once no node is admitted (templates not ready on their boots),
/// and the retry is granted only on an admitted node with an idle slot.
#[tokio::test]
async fn a_retry_waits_for_an_admitted_node_instead_of_holding_on_another_nodes_poll() {
    use aq_role_settings::refusals;
    let mut c = setup().await;
    ready(&c, json!([TEMPLATE])).await;
    republish(&c).await;
    let (pool, task) = (c.env.env.pool.clone(), c.env.lineage.task_id);
    let (node, boot) = (c.request.identity.node_id, c.request.identity.boot_id);
    let first = workspace_successor(&mut c).await;
    let predecessor = first.native.offered.offer.binding.attempt_id;
    native_offer::fail_and_release(&c, predecessor).await;
    let (peer, peer_boot) = admitted_peer(&mut c, 1).await;

    // The polling node polls without workspace bind paths. The peer is
    // admitted with an idle slot, so the retry is not held.
    let mut decisions = aq_server::test_support::scheduling_decisions(&mut c.env.env.state);
    c.request.operation_id = Uuid::new_v4();
    let (status, body) = native_offer::poll(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["body"]["offers"], json!([]), "{body}");
    native_offer::assembled(&c).await;
    let seen = decisions();
    let local = (
        Some(task),
        "hosted_workspace_bind_paths_unadvertised".to_owned(),
    );
    assert!(seen.contains(&local), "{seen:?}");
    assert!(!seen.contains(&(Some(task), HOLD.to_owned())), "{seen:?}");
    assert_eq!(refusals::shown(&pool, task).await, None);
    let inspection = inspect(&c).await;
    let evidence = node_evidence(&inspection, peer);
    assert_eq!(evidence["admitted"], true, "{evidence}");
    assert_eq!(evidence["available_slots"], 1, "{evidence}");
    assert_eq!(node_evidence(&inspection, node)["admitted"], false);
    let code = &inspection["admission"]["reason"]["code"];
    assert!(
        code != "hosted_workspace_unavailable" && code != "hosted_workspace_no_idle_slot",
        "{inspection}"
    );

    // Admission reserves no slot: the peer's slot is busy, and the
    // inspection names that instead of the admitted node alone.
    let now = (c.env.env.state.clock)().timestamp_millis();
    peer_polled(peer, peer_boot, 0, now);
    let inspection = inspect(&c).await;
    assert_eq!(node_evidence(&inspection, peer)["available_slots"], 0);
    assert_eq!(
        inspection["admission"],
        json!({"state":"excluded","reason":{"code":"hosted_workspace_no_idle_slot","nodes":[peer]}})
    );

    // Neither node has the template ready on its current boot. No node is
    // admitted, so the retry is held as before.
    let ready_on = |node: Uuid, boot: Uuid| {
        sqlx::query("UPDATE environment_ready SET boot_id=$2 WHERE node_id=$1")
            .bind(node)
            .bind(boot)
            .execute(&pool)
    };
    ready_on(peer, Uuid::new_v4()).await.unwrap();
    ready_on(node, Uuid::new_v4()).await.unwrap();
    workspace_refused(&mut c, HOLD).await;
    assert_eq!(refusals::shown(&pool, task).await.unwrap()["code"], HOLD);
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_attempts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(attempts, 1, "no attempt without a ready template");

    // The polling node's template is ready on its current boot and it has
    // an idle slot: the retry is granted there, once, and the hold clears.
    ready_on(node, boot).await.unwrap();
    let retry = workspace_successor(&mut c).await;
    let attempt = retry.native.offered.offer.binding.attempt_id;
    assert_ne!(attempt, predecessor);
    assert!(retry.workspace_required);
    assert_eq!(refusals::shown(&pool, task).await, None);
    let replay = workspace_successor(&mut c).await;
    assert_eq!(replay.native.offered.offer.binding.attempt_id, attempt);
    let holding: Vec<Uuid> = sqlx::query_scalar(
        "SELECT attempt_id FROM execution_attempts WHERE task_id=$1 AND holds_task",
    )
    .bind(task)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(holding, [attempt], "one claim on the task");
}

/// An unpublished result of another attempt in this repository binding, held
/// by a central checkpoint receipt (`checkpoint`) or only by its task ref.
/// The rows are the ones `result.publication.show` reads; nothing dispatched.
async fn held_result(c: &Case, head: &str, checkpoint: bool) -> (Uuid, Uuid) {
    let pool = &c.env.env.pool;
    let binding = &c.env.frozen.project.binding;
    let [attempt, report, transfer, receipt, handle, task] =
        std::array::from_fn(|_| Uuid::new_v4());
    let node = c.request.identity.node_id;
    let spec = json!({
        "lifecycle": {"project_id": c.env.lineage.project_id},
        "source": {"repository_id": binding.repository_id,
            "repository_binding_generation": binding.repository_binding_generation},
    });
    let digest = "0".repeat(64);
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO profiled_launches(attempt_id,decision_id,source_observation_id,launch_binding,
         launch_manifest,manifest_digest,execution_spec,execution_spec_digest,graph_task_observation,
         source_binding,offer_expires_at_ms) VALUES($1,$2,$2,'{}','{}',$3,$4,$3,'{}','{}',1)",
    )
    .bind(attempt)
    .bind(Uuid::new_v4())
    .bind(&digest)
    .bind(&spec)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,report_bytes,
         report_digest,receipt_bytes,outcome_artifact_id)
         VALUES($1,$2,$3,$4,'{}',encode(sha256('{}'::bytea),'hex'),'{}',$4)",
    )
    .bind(report)
    .bind(attempt)
    .bind(node)
    .bind(Uuid::new_v4())
    .execute(&mut *tx)
    .await
    .unwrap();
    if checkpoint {
        sqlx::query(
            "INSERT INTO source_transfers(transfer_id,attempt_id,node_id,repository_id,artifact_id,
             import_operation_id,manifest,state) VALUES($1,$2,$3,$4,$5,$6,'{}','retained')",
        )
        .bind(transfer)
        .bind(attempt)
        .bind(node)
        .bind(binding.repository_id)
        .bind(handle)
        .bind(receipt)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head,source_receipt_id)
         VALUES($1,$2,$3,$4,$5)",
    )
    .bind(report)
    .bind(attempt)
    .bind(format!("refs/heads/aq/{task}"))
    .bind(head)
    .bind(checkpoint.then_some(receipt))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    (report, handle)
}

async fn publication_rows(c: &Case) -> i64 {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM delivery_intents)+(SELECT count(*) FROM delivery_publish_dispatches)
         +(SELECT count(*) FROM retained_publication_dispatches)+(SELECT count(*) FROM delivery_tasks)",
    )
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_held_unpublished_result_is_pinned_into_a_verification_attempts_history() {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let mut c = standard_worker().await;
    // The synthetic aq-git retains an unknown handle's ref at a{40}.
    let head = "a".repeat(40);
    let (report, handle) = held_result(&c, &head, true).await;
    let published = publication_rows(&c).await;
    c.labels
        .lock()
        .unwrap()
        .push(format!("git-result:{report}"));
    let offer = workspace_successor_with_history(&mut c, true).await;
    assert!(offer.workspace_required);
    let attempt = offer.native.offered.offer.binding.attempt_id;
    let (status, grant) = get_grant_with_history(&c, &c.env.env.credential, attempt, true).await;
    assert_eq!(status, 200, "{grant}");
    assert_eq!(grant["optional_history"], false);
    assert_eq!(
        grant["branches"],
        json!({format!("requested/results/{report}"): {"head": head, "retention_handle": handle}})
    );

    // The node may fetch the pinned handle through its own attempt grant.
    let repository = c.env.frozen.project.binding.repository_id;
    let fetch = |retained: Uuid| {
        axum::http::Request::post(format!("/v1/git/{repository}/git-upload-pack"))
            .header("authorization", format!("Bearer {}", c.env.env.credential))
            .header("AQ-Attempt", attempt.to_string())
            .header("AQ-Fetch-Retained", retained.to_string())
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let router = aq_server::build_worker_router(c.env.env.state.clone());
    let response = router.clone().oneshot(fetch(handle)).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_ne!(status, 403, "{}", String::from_utf8_lossy(&body));
    let response = router.oneshot(fetch(Uuid::new_v4())).await.unwrap();
    assert_eq!(response.status(), 403);

    // Pinning only read AQ's records and aq-git retention: nothing was published.
    assert_eq!(publication_rows(&c).await, published);
    let still: (String, Option<Uuid>) = sqlx::query_as(
        "SELECT head,source_receipt_id FROM delivery_pushed_results WHERE report_id=$1",
    )
    .bind(report)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(still.0, head);
    assert!(still.1.is_some());
}

#[tokio::test]
async fn a_result_aq_git_cannot_pin_is_a_typed_hold_not_a_publication() {
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../../../protocol/human-graph/v1/schema.json"
    ))
    .unwrap();
    for (head, checkpoint, reason) in [
        // aq-git's handle no longer holds the result's head.
        ("b".repeat(40), true, "retained_source_lost"),
        // Only the task ref holds the head: no handle to fetch it by.
        ("a".repeat(40), false, "result_not_retained_by_handle"),
    ] {
        let mut c = standard_worker().await;
        let (report, _) = held_result(&c, &head, checkpoint).await;
        let published = publication_rows(&c).await;
        c.labels
            .lock()
            .unwrap()
            .push(format!("git-result:{report}"));
        let mut held = None;
        for _ in 0..5 {
            c.request.operation_id = Uuid::new_v4();
            let body = workspace_poll_with_history(&c, true).await;
            assert_eq!(body["body"]["offers"], json!([]), "{body}");
            native_offer::assembled(&c).await;
            let work = super::full_work(&c, c.env.lineage.task_id).await;
            let reasons = work["readiness"]["reasons"].as_array().cloned();
            held = reasons
                .into_iter()
                .flatten()
                .find(|r| r["code"] == "verification_result_unavailable");
            if held.is_some() {
                break;
            }
        }
        let held = held.expect("verification_result_unavailable hold");
        assert_eq!(held["result_id"], json!(report), "{held}");
        assert_eq!(held["reason"], reason, "{held}");
        if reason == "pull_request_not_recorded" {
            assert!(
                held.to_string().contains("project.binding.refs.add"),
                "{held}"
            );
        }
        let shape = &schema["components"]["schemas"]["HumanWork"]["properties"]["readiness"]["properties"]
            ["reasons"]["items"];
        assert!(aq_agent_api::check(&schema, shape, &held), "{held}");
        let launches: i64 = sqlx::query_scalar("SELECT count(*) FROM profiled_launches")
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
        assert_eq!(launches, 1, "only the held result's own launch row");
        assert_eq!(publication_rows(&c).await, published);
    }
}

/// Pull request `number` that AQ recorded for another task of this project's
/// Home repository (`state`), with that task's launch row. Nothing dispatched.
async fn recorded_pull_request(c: &Case, number: i64, state: &str) -> Uuid {
    let pool = &c.env.env.pool;
    let binding = &c.env.frozen.project.binding;
    let [attempt, task] = std::array::from_fn(|_| Uuid::new_v4());
    let spec = json!({
        "task": {"task_id": task},
        "lifecycle": {"project_id": c.env.lineage.project_id},
        "source": {"repository_id": binding.repository_id,
            "repository_binding_generation": binding.repository_binding_generation},
    });
    let digest = "0".repeat(64);
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO profiled_launches(attempt_id,decision_id,source_observation_id,launch_binding,
         launch_manifest,manifest_digest,execution_spec,execution_spec_digest,graph_task_observation,
         source_binding,offer_expires_at_ms) VALUES($1,$2,$2,'{}','{}',$3,$4,$3,'{}','{}',1)",
    )
    .bind(attempt)
    .bind(Uuid::new_v4())
    .bind(&digest)
    .bind(&spec)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,updated_at_ms)
         VALUES($1,$2,$3,$4,'mergeable','passed',1)",
    )
    .bind(task)
    .bind(number)
    .bind(format!("https://example.test/pull/{number}"))
    .bind(state)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    task
}

#[tokio::test]
async fn a_task_bound_to_an_open_pull_request_gets_its_head_as_a_named_ref() {
    use aq_delivery::main_sync::{self, Scope};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let mut c = standard_worker().await;
    let pr_task = recorded_pull_request(&c, 585, "open").await;
    let published = publication_rows(&c).await;
    c.labels.lock().unwrap().push("git-pr:585".into());
    let offer = workspace_successor_with_history(&mut c, true).await;
    assert!(offer.workspace_required);
    let attempt = offer.native.offered.offer.binding.attempt_id;
    let (status, grant) = get_grant_with_history(&c, &c.env.env.credential, attempt, true).await;
    assert_eq!(status, 200, "{grant}");
    assert_eq!(grant["optional_history"], false);

    // The pin is the head central aq-git retained for the pull request's branch.
    let binding = &c.env.frozen.project.binding;
    let scope = Scope::new(
        c.env.lineage.project_id,
        binding.repository_id,
        binding.repository_binding_generation,
        &format!("refs/heads/aq/{pr_task}"),
    );
    let synced = main_sync::latest(&c.env.env.pool, &scope)
        .await
        .unwrap()
        .expect("the pull request branch was retained");
    // The synthetic aq-git retains every ref at a{40}.
    assert_eq!(synced.head, "a".repeat(40));
    assert_eq!(
        grant["branches"],
        json!({"requested/pull/585": {
            "head": synced.head, "retention_handle": synced.retention_handle
        }})
    );

    // The node fetches the pinned head through its own attempt grant, and nothing else.
    let fetch = |retained: Uuid| {
        axum::http::Request::post(format!("/v1/git/{}/git-upload-pack", binding.repository_id))
            .header("authorization", format!("Bearer {}", c.env.env.credential))
            .header("AQ-Attempt", attempt.to_string())
            .header("AQ-Fetch-Retained", retained.to_string())
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let router = aq_server::build_worker_router(c.env.env.state.clone());
    let response = router
        .clone()
        .oneshot(fetch(synced.retention_handle))
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_ne!(status, 403, "{}", String::from_utf8_lossy(&body));
    let response = router.oneshot(fetch(Uuid::new_v4())).await.unwrap();
    assert_eq!(response.status(), 403);

    // Pinning the head published nothing.
    assert_eq!(publication_rows(&c).await, published);
}

#[tokio::test]
async fn a_pull_request_head_aq_cannot_pin_is_a_typed_hold_not_a_silent_start() {
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../../../protocol/human-graph/v1/schema.json"
    ))
    .unwrap();
    for (state, reason) in [
        // AQ has no record of the pull request for this repository.
        (None, "pull_request_not_recorded"),
        // The recorded pull request is no longer open.
        (Some("merged"), "pull_request_not_open"),
    ] {
        let mut c = standard_worker().await;
        if let Some(state) = state {
            recorded_pull_request(&c, 588, state).await;
        }
        c.labels.lock().unwrap().push("git-pr:588".into());
        let mut held = None;
        for _ in 0..5 {
            c.request.operation_id = Uuid::new_v4();
            let body = workspace_poll_with_history(&c, true).await;
            assert_eq!(body["body"]["offers"], json!([]), "{body}");
            native_offer::assembled(&c).await;
            let work = super::full_work(&c, c.env.lineage.task_id).await;
            let reasons = work["readiness"]["reasons"].as_array().cloned();
            held = reasons
                .into_iter()
                .flatten()
                .find(|r| r["code"] == "pull_request_head_unavailable");
            if held.is_some() {
                break;
            }
        }
        let held = held.expect("pull_request_head_unavailable hold");
        assert_eq!(held["pull_request"], 588, "{held}");
        assert_eq!(held["reason"], reason, "{held}");
        if reason == "pull_request_not_recorded" {
            assert!(
                held.to_string().contains("project.binding.refs.add"),
                "{held}"
            );
        }
        let shape = &schema["components"]["schemas"]["HumanWork"]["properties"]["readiness"]["properties"]
            ["reasons"]["items"];
        assert!(aq_agent_api::check(&schema, shape, &held), "{held}");
        let launches: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM profiled_launches WHERE execution_spec#>>'{task,task_id}'=$1",
        )
        .bind(c.env.lineage.task_id.to_string())
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
        assert_eq!(
            launches, 0,
            "no attempt starts without the pull request head"
        );
    }
}

#[path = "hosted_workspace/refs_approval.rs"]
mod refs_approval;
