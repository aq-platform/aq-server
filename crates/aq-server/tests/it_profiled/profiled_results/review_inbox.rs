use super::*;
use aq_server::reviews::{InboxQuery, InboxState};
use serde_json::Value;
use tower::ServiceExt;
fn query() -> InboxQuery {
    InboxQuery {
        project_id: None,
        state: InboxState::Open,
        order: Default::default(),
        limit: 1,
        cursor: None,
    }
}
async fn admit_decision(env: &ReviewEnv) -> aq_review_protocol::DecisionRequest {
    let f = &env.f;
    let request = aq_review_protocol::DecisionRequest {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        decision_id: Uuid::new_v4(),
        subject: env.prepared.subject().artifact().unwrap(),
        eligible_owners: vec![f.actor],
        eligibility_project_revision: 1,
        review_policy: env.prepared.subject().validation_policy.clone(),
        expires_at_ms: NOW + 30000,
    };
    env.service
        .admit(f.actor, &env.prepared, &request)
        .await
        .unwrap();
    request
}

#[tokio::test]
async fn authorized_review_inbox_pages_actual_owner_records_and_binds_cursors() {
    let env = review_env(1).await;
    let f = &env.f;
    for _ in 0..3 {
        admit_decision(&env).await;
    }
    let first = env.service.inbox(f.actor, &query()).await.unwrap();
    assert_eq!(first.items.len(), 1);
    let detail = env
        .service
        .inspect(f.actor, first.items[0].decision_id)
        .await
        .unwrap();
    assert_eq!(
        detail["recorded_result"]["report_id"],
        json!(env.report.report_id)
    );
    assert!(
        !detail["acceptance_criteria"][0]["text"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    let token = first.next_cursor.clone().unwrap();
    assert!(!token.contains(&first.items[0].decision_id.to_string()));
    f.time.store((NOW + 30000) as i64, Ordering::SeqCst);
    let mut expired = query();
    expired.cursor = Some(token.clone());
    assert!(env.service.inbox(f.actor, &expired).await.is_err());
    f.time.store(NOW as i64, Ordering::SeqCst);
    let mut next = query();
    next.cursor = Some(token.clone());
    let second = env.service.inbox(f.actor, &next).await.unwrap();
    assert_eq!(second.items.len(), 1);
    assert!(second.items[0].decision_id > first.items[0].decision_id);
    assert!(first.items[0].eligible_owner && first.items[0].current_report_head);
    assert_eq!(first.items[0].report_id, env.report.report_id);
    for changed in [
        InboxQuery {
            state: InboxState::Closed,
            ..next.clone()
        },
        InboxQuery {
            project_id: Some(Uuid::new_v4()),
            ..next.clone()
        },
        InboxQuery {
            limit: 2,
            ..next.clone()
        },
    ] {
        assert!(env.service.inbox(f.actor, &changed).await.is_err());
    }
    next.cursor = Some(format!("ff{}", &token[2..]));
    assert!(env.service.inbox(f.actor, &next).await.is_err());
    let foreign_project = env
        .service
        .inbox(
            f.actor,
            &InboxQuery {
                project_id: Some(Uuid::new_v4()),
                ..query()
            },
        )
        .await
        .unwrap();
    assert!(foreign_project.items.is_empty() && foreign_project.next_cursor.is_none());
    let outsider = Uuid::new_v4();
    sqlx::query("INSERT INTO users(id,email,role,created_at) VALUES($1,'unlisted-owner@localhost','owner',now())").bind(outsider).execute(&f.db.pool().await).await.unwrap();
    let hidden = env.service.inbox(outsider, &query()).await.unwrap();
    assert!(hidden.items.is_empty());
    let mut foreign_cursor = query();
    foreign_cursor.cursor = Some(token.clone());
    assert!(env.service.inbox(outsider, &foreign_cursor).await.is_err());
    let app = aq_server::build_admin_router_with_policy_owners(
        f.state.clone(),
        None,
        Some(Arc::new(env.service.clone())),
    );
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/reviews/decisions?state=open&limit=2")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let bytes = axum::body::to_bytes(response.into_body(), 524288)
        .await
        .unwrap();
    let response: aq_server::reviews::InboxPage = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(response.api_version, "review-inbox-1");
    assert_eq!(response.items.len(), 2);
    optional_browser(&env, first.items[0].decision_id).await;
    sqlx::query("UPDATE users SET role='viewer' WHERE id=$1")
        .bind(f.actor)
        .execute(&f.db.pool().await)
        .await
        .unwrap();
    assert!(env.service.inbox(f.actor, &query()).await.is_err());
    env.peer.abort();
}

/// Explicit local-development qualification only. Uses the persisted fixture's
/// actual protected owner and the supplied verified production bundle. No mock
/// interception, fabricated browser responses or browser decision mutation.
async fn optional_browser(env: &ReviewEnv, decision: Uuid) {
    let Some(script) = std::env::var_os("AQ_TEST_REVIEW_BROWSER_SCRIPT") else {
        assert!(std::env::var_os("AQ_TEST_REVIEW_DASHBOARD_DIR").is_none());
        return;
    };
    let bundle = std::env::var_os("AQ_TEST_REVIEW_DASHBOARD_DIR")
        .expect("explicit browser probe requires production dashboard bundle");
    let assets =
        aq_server::dashboard_assets::DashboardAssets::load(std::path::Path::new(&bundle)).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mut state = env.f.state.clone();
    let mut config = (*state.config).clone();
    config.server.public_origin = origin.clone();
    state.config = Arc::new(config);
    let router = aq_server::build_admin_router_with_dashboard_and_policy_owners(
        state,
        None,
        Some(Arc::new(env.service.clone())),
        Arc::new(assets),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut probe = tokio::process::Command::new("node")
        .arg(script)
        .env("AQ_LIVE_URL", origin)
        .env("AQ_LIVE_DECISION_ID", decision.to_string())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(25), probe.wait()).await;
    server.abort();
    assert!(
        result
            .expect("bounded actual review browser probe")
            .unwrap()
            .success()
    );
}

async fn dashboard_call(
    app: &axum::Router,
    path: &str,
    body: Option<Value>,
) -> (axum::http::StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(path)
                .method(if body.is_some() { "POST" } else { "GET" })
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    body.map(|b| b.to_string()).unwrap_or_default(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 524288)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}
#[tokio::test]
async fn dashboard_decision_resolve_binds_subject_and_shares_native_finality() {
    let env = review_env(1).await;
    let f = &env.f;
    let app = aq_server::build_admin_router_with_policy_owners(
        f.state.clone(),
        None,
        Some(Arc::new(env.service.clone())),
    );
    for legacy_first in [false, true] {
        let request = admit_decision(&env).await;
        let op = Uuid::new_v4();
        let answer = json!({"schema_version":1,"operation_id":op,"decision_id":request.decision_id,"expected_decision_revision":1,"choice":"approve","comment":"Reviewed exact source"});
        let mut payload = answer.clone();
        payload["expected_subject"] = json!(request.subject);
        let action = json!({"operation_id":op,"kind":"decision.resolve","subject":{"type":"decision","id":request.decision_id,"revision":"1"},"expected_versions":{"decision":"1"},"payload":payload});
        let legacy = format!("/api/reviews/decisions/{}/resolve", request.decision_id);
        if legacy_first {
            assert_eq!(
                dashboard_call(&app, &legacy, Some(answer.clone())).await.0,
                200
            );
        }
        let mut wrong = action.clone();
        wrong["payload"]["expected_subject"]["version"] = json!("2");
        assert_eq!(
            dashboard_call(&app, "/api/v1/actions", Some(wrong)).await.0,
            409
        );
        let (code, created) = dashboard_call(&app, "/api/v1/actions", Some(action.clone())).await;
        assert_eq!(code, 200, "{created}");
        assert_eq!(created["data"]["disposition"], "confirmed");
        assert_eq!(
            created["data"]["affected_entities"][0]["id"],
            json!(request.decision_id)
        );
        let (code, native) = dashboard_call(&app, &legacy, Some(answer.clone())).await;
        assert_eq!(code, 200, "{native}");
        assert_eq!(native["finality"]["operation_id"], json!(op));
        assert_eq!(
            dashboard_call(&app, "/api/v1/actions", Some(action.clone()))
                .await
                .1["data"],
            created["data"]
        );
        assert_eq!(
            dashboard_call(&app, &format!("/api/v1/operations/{op}"), None)
                .await
                .1["data"],
            created["data"]
        );
        let mut changed = action;
        changed["payload"]["choice"] = json!("reject");
        assert_eq!(
            dashboard_call(&app, "/api/v1/actions", Some(changed))
                .await
                .0,
            409
        );
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM human_decision_finality")
        .fetch_one(&f.db.pool().await)
        .await
        .unwrap();
    assert_eq!(count, 2);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM review_owner_outbox")
        .fetch_one(&f.db.pool().await)
        .await
        .unwrap();
    assert_eq!(count, 2);
    sqlx::query("UPDATE users SET role='viewer' WHERE id=$1")
        .bind(f.actor)
        .execute(&f.db.pool().await)
        .await
        .unwrap();
    let op: Uuid = sqlx::query_scalar("SELECT operation_id FROM dashboard_operations LIMIT 1")
        .fetch_one(&f.db.pool().await)
        .await
        .unwrap();
    assert_eq!(
        dashboard_call(&app, &format!("/api/v1/operations/{op}"), None)
            .await
            .0,
        404
    );
    env.peer.abort();
}

/// An open question with choices, escalated by a supervisor who recommends one.
async fn ask_escalated_question(env: &ReviewEnv) -> Uuid {
    use aq_server::agent_access::questions;
    let f = &env.f;
    let option = |id: &str, label: &str| questions::ChoiceOption {
        option_id: id.into(),
        label: label.into(),
        checkpoint_action: None,
        workspace_approval: None,
    };
    let shape = questions::QuestionShape {
        options: Some(vec![
            option("postgres", "Postgres"),
            option("sqlite", "SQLite"),
        ]),
        result: None,
    };
    let asked = questions::ask_with(
        &f.state,
        f.node.node_id,
        env.report.binding.attempt_id,
        questions::Submission::new(
            Uuid::new_v4(),
            "Which database should the migration target?",
        ),
        &shape,
    )
    .await
    .unwrap();
    let id: Uuid = asked["decision_id"].as_str().unwrap().parse().unwrap();
    let l = &f.selection.lineage;
    sqlx::query("INSERT INTO owner_decision_escalations(decision_id,revision,subject_kind,project_id,task_id,choices,content,created_at_ms,recommended_choice) VALUES($1,1,'question',$2,$3,$4,'AQ owner decision needed',1,'SQLite')")
        .bind(id)
        .bind(l.project_id)
        .bind(l.task_id)
        .bind(json!(["Postgres", "SQLite"]))
        .execute(&f.db.pool().await)
        .await
        .unwrap();
    id
}

/// Owner decision 2026-12-09: Needs you lists the decisions the owner answers,
/// review decisions and open questions, and no failed result.
#[tokio::test]
async fn overview_attention_lists_waiting_decision_and_open_question_not_a_failure() {
    let env = Box::pin(review_env_for_outcome(1, None, false, true)).await;
    let lineage = &env.f.selection.lineage;
    sqlx::query("INSERT INTO result_task_projection(project_id,task_id,title,task_state,live,graph_version,observed_at_ms) VALUES($1,$2,'Repair the dashboard','completed',true,1,1000)")
        .bind(lineage.project_id)
        .bind(lineage.task_id)
        .execute(&env.f.db.pool().await)
        .await
        .unwrap();
    let request = admit_decision(&env).await;
    let question = ask_escalated_question(&env).await;
    let app = aq_server::build_admin_router_with_policy_owners(
        env.f.state.clone(),
        None,
        Some(Arc::new(env.service.clone())),
    );
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::get("/api/v1/overview")
                .header("x-aq-dev-email", "owner@localhost")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1048576)
            .await
            .unwrap(),
    )
    .unwrap();
    let items = body["data"]["attention"].as_array().unwrap();
    let mut kinds: Vec<&str> = items.iter().map(|v| v["kind"].as_str().unwrap()).collect();
    kinds.sort();
    assert_eq!(kinds, ["decision", "question"], "{body}");
    assert!(items.iter().all(|v| v["subject"]["revision"].is_string()));
    assert!(
        !body["data"]["recent_outcomes"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let typed: aq_server::dashboard_api::contract::Envelope<
        aq_server::dashboard_api::contract::Overview,
    > = serde_json::from_value(body.clone()).unwrap();
    assert_eq!(serde_json::to_value(typed).unwrap(), body);
    if std::env::var_os("AQ_DASHBOARD_WRITE_FIXTURES").is_some() {
        std::fs::write(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../protocol/dashboard-read/v1/fixtures/overview-nonempty.json"),
            format!("{}\n", serde_json::to_string_pretty(&body).unwrap()),
        )
        .unwrap();
    }
    let project = env.prepared.subject().project_id;
    let decision = items.iter().find(|v| v["kind"] == "decision").unwrap();
    assert_eq!(decision["subject"]["id"], json!(request.decision_id));
    assert_eq!(decision["subject"]["revision"], "1");
    assert!(decision["since"].is_null());
    assert!(decision["action"].is_null());
    assert_eq!(decision["project"]["id"], json!(project));
    let asked = items.iter().find(|v| v["kind"] == "question").unwrap();
    let subject = json!({"type": "question", "id": question, "revision": "1"});
    assert_eq!(asked["subject"], subject);
    assert_eq!(asked["project"]["id"], json!(project));
    assert_eq!(
        asked["reason"],
        "Which database should the migration target?"
    );
    assert_eq!(
        asked["action"],
        json!({"kind": "question.answer", "label": "Answer", "subject": subject})
    );
    assert_eq!(asked["dismissible"], true, "{asked}");
    assert_eq!(
        asked["question"],
        json!({
            "task_id": env.f.selection.lineage.task_id,
            "text": "Which database should the migration target?",
            "choices": ["Postgres", "SQLite"],
            "recommended_choice": "SQLite"
        })
    );
    assert_eq!(body["data"]["counts"]["needs_you"]["value"], items.len());
    assert_eq!(body["data"]["counts"]["needs_you"]["accuracy"], "exact");
    let retained = Box::pin(aq_server::profiled_execution::human_results::read_as(
        &env.f.state,
        &env.f
            .state
            .store
            .find_user_by_binding("dev", "owner@localhost")
            .await
            .unwrap()
            .unwrap(),
        &aq_server::profiled_execution::human_results::Page::default(),
        None,
    ))
    .await
    .unwrap();
    let digest = format!("sha256:{}", retained.items[0].revision);
    // The failed result stays a recent outcome and on its own read.
    let outcome = body["data"]["recent_outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["subject"]["id"] == json!(env.report.report_id))
        .unwrap();
    assert_eq!(outcome["subject"]["revision"], digest);
    assert_eq!(outcome["subject"]["title"], "Repair the dashboard");
    assert_eq!(outcome["project"]["id"], json!(project));
    assert_eq!(outcome["outcome"], "process_failed");
    // The dashboard links `sha256:<hex>` references to the results detail route
    // using the bare hex revision; every Overview result link must resolve there.
    let bare = outcome["subject"]["revision"]
        .as_str()
        .unwrap()
        .strip_prefix("sha256:")
        .unwrap();
    let uri = format!(
        "/api/v1/results/{}/revisions/{bare}",
        outcome["subject"]["id"].as_str().unwrap()
    );
    let detail = app
        .clone()
        .oneshot(
            axum::http::Request::get(uri)
                .header("x-aq-dev-email", "owner@localhost")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(detail.status(), 200, "overview result link must resolve");
    assert_eq!(outcome["at"], "1970-01-01T00:16:40.000Z");
    assert_eq!(body["coverage"]["state"], "partial");
    let sources = body["data"]["sources"].as_array().unwrap();
    assert!(
        sources.iter().any(|v| v["source"] == "questions"
            && v["total"]["value"] == 1
            && v["coverage"]["state"] == "complete"),
        "{body}"
    );
    assert!(!body.to_string().contains("question_owner_not_mounted"));
    assert!(!body.to_string().contains("blocked_task_owner_not_mounted"));
    assert!(sources.iter().any(|v| v["source"] == "results"
        && v["observation"]["observed_at"] == "1970-01-01T00:16:40.000Z"
        && v["total"]["value"] == 1));
    assert_overview_authorization_and_partial_sources(&env, &app, request.decision_id).await;
    env.peer.abort();
}

async fn send(
    app: &axum::Router,
    method: &str,
    path: &str,
    email: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("x-aq-dev-email", email)
        .header("x-aq-request", "1")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            body.map(|b| b.to_string()).unwrap_or_default(),
        ))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 1048576)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn attention_ids(items: &Value) -> Vec<String> {
    let mut ids: Vec<String> = items
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

/// Owner report: the overview counted entries that View All did not list and
/// nothing could clear. The list is the overview's own list. Since 2026-12-09
/// it holds only what the owner answers. Cleared questions remain answerable.
#[tokio::test]
async fn view_all_matches_the_overview_and_an_answer_removes_the_question() {
    use aq_server::agent_access::questions;
    let owner = "owner@localhost";
    let env = Box::pin(review_env_for_outcome(1, None, false, true)).await;
    let request = admit_decision(&env).await;
    let pool = env.f.db.pool().await;
    // Independent failed internal work: not the task or result behind the review gate.
    let run = Uuid::new_v4();
    sqlx::query("INSERT INTO internal_tasks(id,purpose,request,candidates,status,blocking,deadline_at_ms,created_at_ms,affected_kind,affected_id,escalate,escalation,escalated_at_ms) VALUES($1,'routing_classification','{}','[]','failed',false,60000,1000,'playbook_source','routing',true,'owner',2000)")
        .bind(run).execute(&pool).await.unwrap();
    let asked = questions::ask(
        &env.f.state,
        env.f.node.node_id,
        env.report.binding.attempt_id,
        questions::Submission::new(Uuid::new_v4(), "May I drop the legacy table?"),
    )
    .await
    .unwrap();
    let question: Uuid = asked["decision_id"].as_str().unwrap().parse().unwrap();
    let app = aq_server::build_admin_router_with_policy_owners(
        env.f.state.clone(),
        None,
        Some(Arc::new(env.service.clone())),
    );
    let overview = overview_as(&app, "/api/v1/overview", owner).await;
    let list = overview_as(&app, "/api/v1/attention", owner).await;
    let entries = &overview["data"]["attention"];
    let mut kinds: Vec<&str> = (entries.as_array().unwrap().iter())
        .map(|v| v["kind"].as_str().unwrap())
        .collect();
    kinds.sort();
    assert_eq!(kinds, ["decision", "question"], "{overview}");
    assert_eq!(
        attention_ids(&list["data"]["items"]),
        attention_ids(entries)
    );
    assert_eq!(
        list["data"]["total"],
        overview["data"]["counts"]["needs_you"]
    );
    assert_eq!(overview["data"]["counts"]["needs_you"]["value"], 2);
    assert_eq!(list["data"]["has_more"], false);
    let names = |v: &Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|s| s["source"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        names(&list["data"]["sources"]),
        names(&overview["data"]["sources"])
    );
    assert!(!names(&overview["data"]["sources"]).contains(&"internal_work".to_owned()));
    // Paging visits every entry once, whatever the page size.
    let mut seen = vec![];
    let mut path = "/api/v1/attention?limit=1".to_owned();
    loop {
        let page = overview_as(&app, &path, owner).await;
        let items = page["data"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{page}");
        seen.push(items[0].clone());
        match page["data"]["next_cursor"].as_str() {
            Some(next) => path = format!("/api/v1/attention?limit=1&cursor={next}"),
            None => break,
        }
    }
    assert_eq!(attention_ids(&json!(seen)), attention_ids(entries));
    let questions_only = overview_as(&app, "/api/v1/attention?kind=question", owner).await;
    assert_eq!(questions_only["data"]["total"]["value"], 1);
    assert_eq!(
        questions_only["data"]["items"][0]["subject"]["id"],
        json!(question)
    );
    // Older clients may still filter by a kind that no longer has entries.
    for kind in [
        "failed",
        "internal_work",
        "worker_offline",
        "uncertain_operation",
        "blocked",
    ] {
        let none = overview_as(&app, &format!("/api/v1/attention?kind={kind}"), owner).await;
        assert!(
            none["data"]["items"].as_array().unwrap().is_empty(),
            "{kind}: {none}"
        );
        assert_eq!(none["data"]["total"]["value"], 0, "{kind}");
    }
    for bad in [
        "/api/v1/attention?kind=nonsense",
        "/api/v1/attention?cursor=nonsense",
        "/api/v1/attention?limit=0",
    ] {
        assert_eq!(send(&app, "GET", bad, owner, None).await.0, 422, "{bad}");
    }
    // The failed internal run is unchanged: still the owner's, on its own read.
    let escalation: String =
        sqlx::query_scalar("SELECT escalation FROM internal_tasks WHERE id=$1")
            .bind(run)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(escalation, "owner");

    let find = |kind: &str| {
        entries
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["kind"] == kind)
            .cloned()
            .unwrap()
    };
    // Pending review decisions stay protected.
    {
        let entry = find("decision");
        assert!(entry.get("dismissible").is_none(), "{entry}");
        let path = format!(
            "/api/v1/attention/{}/dismiss",
            entry["id"].as_str().unwrap()
        );
        let body = json!({"expected_revision": entry["subject"]["revision"]});
        let (status, body) = send(&app, "POST", &path, owner, Some(body)).await;
        assert_eq!(
            (status, &body["code"]),
            (409, &json!("attention_not_dismissible"))
        );
    }
    let open = env.service.inbox(env.f.actor, &query()).await.unwrap();
    assert_eq!(open.items[0].decision_id, request.decision_id);
    assert_eq!(open.items[0].state, "pending");
    // The dismissal endpoint keeps working for older clients.
    let revision: String = sqlx::query_scalar("SELECT xmin::text FROM internal_tasks WHERE id=$1")
        .bind(run)
        .fetch_one(&pool)
        .await
        .unwrap();
    let dismissals = format!("/api/v1/attention/internal_work:{run}/dismiss");
    let clear = json!({"expected_revision": revision});
    sqlx::query("INSERT INTO users(id,email,role,issuer,subject,created_at) VALUES($1,'attention-viewer@localhost','viewer','dev','attention-viewer@localhost',now())").bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    let viewer = "attention-viewer@localhost";
    let (status, _) = send(&app, "POST", &dismissals, viewer, Some(clear.clone())).await;
    assert_eq!(status, 403);
    for bad in [
        json!({}),
        json!({"attention_id": ""}),
        json!({"attention_id": format!("internal_work:{run}"), "x": 1}),
    ] {
        let (status, _) = send(&app, "POST", &dismissals, owner, Some(bad)).await;
        assert_eq!(status, 422);
    }
    let (status, body) = send(&app, "POST", &dismissals, owner, Some(clear.clone())).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["dismissed"], true);
    let original = body;
    let (status, body) = send(&app, "POST", &dismissals, owner, Some(clear)).await;
    assert_eq!(status, 200);
    assert_eq!(body, original);

    // Clearing is revision-pinned and leaves the underlying question answerable.
    let entry = find("question");
    assert_eq!(entry["dismissible"], true);
    let path = format!(
        "/api/v1/attention/{}/dismiss",
        entry["id"].as_str().unwrap()
    );
    let clear = json!({"expected_revision": "1"});
    assert_eq!(
        send(&app, "POST", &path, viewer, Some(clear.clone()))
            .await
            .0,
        403
    );
    let stale = send(
        &app,
        "POST",
        &path,
        owner,
        Some(json!({"expected_revision":"2"})),
    )
    .await;
    assert_eq!(stale.1["code"], "attention_revision_changed");
    let first = send(&app, "POST", &path, owner, Some(clear.clone())).await;
    assert_eq!(first.0, 200, "{first:?}");
    assert_eq!(first, send(&app, "POST", &path, owner, Some(clear)).await);
    let hidden = overview_as(&app, "/api/v1/overview", owner).await;
    assert_eq!(hidden["data"]["counts"]["needs_you"]["value"], 1);
    let page = overview_as(&app, "/api/v1/attention?kind=question", owner).await;
    assert_eq!(page["data"]["items"], json!([]));
    let other = "other-attention-owner@localhost";
    sqlx::query("INSERT INTO users(id,email,role,issuer,subject,created_at) VALUES($1,$2,'owner','dev',$2,now())").bind(Uuid::new_v4()).bind(other).execute(&pool).await.unwrap();
    let other_page = overview_as(&app, "/api/v1/attention?kind=question", other).await;
    assert_eq!(
        other_page["data"]["items"][0]["subject"]["id"],
        json!(question)
    );

    // Answering the question removes it from both views and from the count.
    let before = overview["data"]["counts"]["needs_you"]["value"]
        .as_u64()
        .unwrap();
    questions::answer(
        &env.f.state,
        env.f.actor,
        questions::DecisionRevision::new(question, 1),
        questions::Submission::new(Uuid::new_v4(), "Yes"),
    )
    .await
    .unwrap();
    let reloaded = aq_server::build_admin_router_with_policy_owners(
        env.f.state.clone(),
        None,
        Some(Arc::new(env.service.clone())),
    );
    for router in [&app, &reloaded] {
        let after = overview_as(router, "/api/v1/overview", owner).await;
        let list = overview_as(router, "/api/v1/attention", owner).await;
        let remaining = &after["data"]["attention"];
        assert!(
            !remaining
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["subject"]["id"] == json!(question))
        );
        assert!(
            remaining
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["kind"] == "decision")
        );
        assert_eq!(after["data"]["counts"]["needs_you"]["value"], before - 1);
        assert_eq!(
            attention_ids(&list["data"]["items"]),
            attention_ids(remaining)
        );
        assert_eq!(list["data"]["total"], after["data"]["counts"]["needs_you"]);
    }
    env.peer.abort();
}

/// Internal work is no attention entry, but an older client may still try to
/// dismiss one: a run whose affected record is behind an open review gate is
/// refused, as before.
#[tokio::test]
async fn internal_dismissals_cannot_touch_affected_review_gates() {
    let env = Box::pin(review_env_for_outcome(1, None, false, true)).await;
    let pool = env.f.db.pool().await;
    let run = Uuid::new_v4();
    // A result is not an openable internal-work subject. Gate checks must
    // still follow the run's affected_id.
    sqlx::query("INSERT INTO internal_tasks(id,purpose,request,candidates,status,blocking,deadline_at_ms,created_at_ms,affected_kind,affected_id,escalate,escalation,escalated_at_ms) VALUES($1,'routing_classification','{}','[]','failed',false,60000,1000,'result',$2,true,'owner',2000)")
        .bind(run).bind(env.report.report_id.to_string()).execute(&pool).await.unwrap();
    let id = format!("internal_work:{run}");
    let app = aq_server::build_admin_router_with_policy_owners(
        env.f.state.clone(),
        None,
        Some(Arc::new(env.service.clone())),
    );
    let owner = "owner@localhost";
    let before = overview_as(&app, "/api/v1/overview", owner).await;
    assert!(!attention_ids(&before["data"]["attention"]).contains(&id));
    let revision: String = sqlx::query_scalar("SELECT xmin::text FROM internal_tasks WHERE id=$1")
        .bind(run)
        .fetch_one(&pool)
        .await
        .unwrap();
    let path = format!("/api/v1/attention/{id}/dismiss");
    let body = json!({"expected_revision": revision});
    assert_eq!(
        send(&app, "POST", &path, owner, Some(body.clone())).await.0,
        200
    );

    let request = admit_decision(&env).await;
    let after = overview_as(&app, "/api/v1/overview", owner).await;
    let list = overview_as(&app, "/api/v1/attention", owner).await;
    assert!(!attention_ids(&after["data"]["attention"]).contains(&id));
    assert_eq!(
        attention_ids(&after["data"]["attention"]),
        attention_ids(&list["data"]["items"])
    );
    assert_eq!(after["data"]["counts"]["needs_you"], list["data"]["total"]);
    assert_eq!(
        after["data"]["counts"]["needs_you"]["value"]
            .as_u64()
            .unwrap() as usize,
        after["data"]["attention"].as_array().unwrap().len()
    );
    let (status, refusal) = send(&app, "POST", &path, owner, Some(body)).await;
    assert_eq!(status, 409, "{refusal}");
    assert_eq!(refusal["code"], "attention_not_dismissible");
    let open = env.service.inbox(env.f.actor, &query()).await.unwrap();
    assert_eq!(open.items[0].decision_id, request.decision_id);
    assert_eq!(open.items[0].state, "pending");
    env.peer.abort();
}

async fn assert_overview_authorization_and_partial_sources(
    env: &ReviewEnv,
    app: &axum::Router,
    decision: Uuid,
) {
    let pool = env.f.db.pool().await;
    for (email, role) in [
        ("other-owner@localhost", "owner"),
        ("excluded-viewer@localhost", "viewer"),
    ] {
        sqlx::query("INSERT INTO users(id,email,role,issuer,subject,created_at) VALUES($1,$2,$3,'dev',$2,now())").bind(Uuid::new_v4()).bind(email).bind(role).execute(&pool).await.unwrap();
        let other = overview_as(app, "/api/v1/overview", email).await;
        assert!(!other.to_string().contains(&decision.to_string()));
        if role == "viewer" {
            assert!(other["data"]["attention"].as_array().unwrap().is_empty());
        }
    }
    let excluded = overview_as(
        app,
        &format!("/api/v1/overview?scope=project:{}", Uuid::new_v4()),
        "owner@localhost",
    )
    .await;
    assert!(excluded["data"]["attention"].as_array().unwrap().is_empty());
    assert!(
        excluded["data"]["recent_outcomes"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !excluded
            .to_string()
            .contains(&env.report.report_id.to_string())
    );
    // A missing mounted review owner is an unknown contribution, never zero.
    let unmounted = aq_server::build_admin_router(env.f.state.clone());
    let partial = overview_as(&unmounted, "/api/v1/overview", "owner@localhost").await;
    assert!(partial["data"]["counts"]["needs_you"]["value"].is_null());
    let kinds: Vec<&Value> = (partial["data"]["attention"].as_array().unwrap().iter())
        .map(|v| &v["kind"])
        .collect();
    assert_eq!(kinds, [&json!("question")], "{partial}");
    // An unavailable result owner is contained within the source contribution.
    sqlx::query("ALTER TABLE profiled_result_reports RENAME TO unavailable_result_reports")
        .execute(&pool)
        .await
        .unwrap();
    let partial = overview_as(&unmounted, "/api/v1/overview", "owner@localhost").await;
    assert!(
        partial["data"]["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["source"] == "results" && v["total"]["value"].is_null())
    );
    assert!(
        partial["data"]["recent_outcomes"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn overview_attempts_source_survives_a_node_lock_held_during_the_results_read() {
    // QA SO-01: the results and attempts sources lock the same node rows; run
    // together, attempts lost its 250 ms lock wait and flapped to unknown.
    let env = Box::pin(review_env_for_outcome(1, None, false, true)).await;
    let app = aq_server::build_admin_router(env.f.state.clone());
    let pool = env.f.db.pool().await;
    let mut held = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR UPDATE")
        .bind(env.report.identity.node_id)
        .execute(&mut *held)
        .await
        .unwrap();
    let reading =
        tokio::spawn(async move { overview_as(&app, "/api/v1/overview", "owner@localhost").await });
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    held.commit().await.unwrap();
    let body = reading.await.unwrap();
    let sources = body["data"]["sources"].as_array().unwrap();
    assert!(
        sources
            .iter()
            .any(|v| v["source"] == "results" && v["total"]["value"] == 1),
        "{body}"
    );
    assert!(
        sources
            .iter()
            .any(|v| v["source"] == "attempts" && v["total"]["value"] == 1),
        "{body}"
    );
    assert!(
        !sources
            .iter()
            .any(|v| v["source"] == "attempts_and_workers"),
        "{body}"
    );
    assert!(
        body["data"]["counts"]["recovering"]["value"].is_number(),
        "{body}"
    );
    env.peer.abort();
}

pub(super) async fn overview_as(app: &axum::Router, path: &str, email: &str) -> Value {
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::get(path)
                .header("x-aq-dev-email", email)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1048576)
            .await
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn overview_running_and_recovering_use_started_and_stopped_owners() {
    let (f, start, _) = Box::pin(prepare(true, false)).await;
    let app = aq_server::build_admin_router(f.state.clone());
    let running = overview_as(&app, "/api/v1/overview", "owner@localhost").await;
    assert_eq!(
        running["data"]["counts"]["running"]["value"], 1,
        "{running}"
    );
    assert_eq!(running["data"]["counts"]["recovering"]["value"], 0);
    let auth = context(&f).await;
    stopped::record(&f.state, &auth, &native_started::stop_request(&start))
        .await
        .unwrap();
    let stopped = overview_as(&app, "/api/v1/overview", "owner@localhost").await;
    assert_eq!(stopped["data"]["counts"]["running"]["value"], 0);
    assert_eq!(
        stopped["data"]["counts"]["recovering"]["value"], 1,
        "{stopped}"
    );
}

/// G11 X14–X19 contract over the actual owner: kind/payload/judgment,
/// requester and submission time, open total and impact order, previous
/// responses and change summary, the Defer choice, and evidence viewed state.
#[tokio::test]
async fn decision_view_contract_serves_kind_history_defer_and_evidence() {
    let env = review_env(1).await;
    let f = &env.f;
    let app = aq_server::build_admin_router_with_policy_owners(
        f.state.clone(),
        None,
        Some(Arc::new(env.service.clone())),
    );
    let first = admit_decision(&env).await.decision_id;
    let answer = json!({"schema_version":1,"operation_id":Uuid::new_v4(),"decision_id":first,"expected_decision_revision":1,"choice":"reject","comment":"Needs a test"});
    let (code, body) = dashboard_call(
        &app,
        &format!("/api/reviews/decisions/{first}/resolve"),
        Some(answer),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let second = admit_decision(&env).await.decision_id;
    let third = admit_decision(&env).await.decision_id;

    // X14/X15/X16 on the inbox item and page.
    let page = env
        .service
        .inbox(
            f.actor,
            &InboxQuery {
                limit: 50,
                ..query()
            },
        )
        .await
        .unwrap();
    assert_eq!(page.open_total, Some(2));
    assert_eq!(page.items.len(), 2);
    let item = &page.items[0];
    assert_eq!(item.kind, aq_server::reviews::DecisionKind::Review);
    assert_eq!(item.requested_by.user_id, f.actor);
    assert_eq!(item.submitted_at_ms, Some(NOW));
    assert_eq!(item.kind_payload.subject_profile, "code_review_v1");
    assert_eq!(
        item.kind_payload.criteria_count as usize,
        env.prepared.subject().criteria.len()
    );
    // No graph runtime in this fixture: enrichment is null, never an error.
    assert!(item.title.is_none() && item.impact.is_none());
    assert!(
        item.requested_judgment
            .contains(&format!("task {}", item.task_id))
    );
    assert_deferral_replay_and_expiry(&app, first, second).await;
    assert_impact_pagination_and_cursor_binding(&env, second, third).await;

    assert_decision_history_and_evidence(&env, &app, first, second).await;
    env.peer.abort();
}

async fn assert_impact_pagination_and_cursor_binding(env: &ReviewEnv, second: Uuid, third: Uuid) {
    let f = &env.f;
    let impact = env
        .service
        .inbox(
            f.actor,
            &InboxQuery {
                order: aq_server::reviews::InboxOrder::Impact,
                ..query()
            },
        )
        .await
        .unwrap();
    assert_eq!(impact.order, aq_server::reviews::InboxOrder::Impact);
    assert!(!impact.order_complete);
    assert_eq!(impact.open_total, Some(2));
    // Equal (unknown) impact: the undeferred decision ranks first.
    assert_eq!(impact.items[0].decision_id, third);
    let mut more = query();
    more.order = aq_server::reviews::InboxOrder::Impact;
    more.cursor = impact.next_cursor.clone();
    let rest = env.service.inbox(f.actor, &more).await.unwrap();
    assert_eq!(rest.items[0].decision_id, second);
    assert_eq!(rest.items[0].deferred_until_ms, Some(NOW + 20000));
    assert!(rest.next_cursor.is_none());
    // Cursors bind the order.
    more.order = aq_server::reviews::InboxOrder::Decision;
    assert!(env.service.inbox(f.actor, &more).await.is_err());
    assert!(
        env.service
            .inbox(
                f.actor,
                &InboxQuery {
                    state: InboxState::Closed,
                    order: aq_server::reviews::InboxOrder::Impact,
                    ..query()
                },
            )
            .await
            .is_err()
    );
}

async fn assert_deferral_replay_and_expiry(app: &axum::Router, first: Uuid, second: Uuid) {
    // X18: defer is non-final, per-owner, bounded by expiry, idempotent.
    let op = Uuid::new_v4();
    let defer = format!("/api/reviews/decisions/{second}/defer");
    let late = json!({"operation_id":op,"expected_decision_revision":1,"until_ms":NOW+30001});
    assert_eq!(dashboard_call(app, &defer, Some(late)).await.0, 400);
    let body = json!({"operation_id":op,"expected_decision_revision":1,"until_ms":NOW+20000});
    let (code, deferred) = dashboard_call(app, &defer, Some(body.clone())).await;
    assert_eq!(code, 200, "{deferred}");
    assert_eq!(deferred["deferred_until_ms"], NOW + 20000);
    assert_eq!(dashboard_call(app, &defer, Some(body)).await.0, 200);
    let changed = json!({"operation_id":op,"expected_decision_revision":1,"until_ms":NOW+10000});
    assert_eq!(dashboard_call(app, &defer, Some(changed)).await.0, 409);
    let closed =
        json!({"operation_id":Uuid::new_v4(),"expected_decision_revision":1,"until_ms":NOW+10000});
    assert_eq!(
        dashboard_call(
            app,
            &format!("/api/reviews/decisions/{first}/defer"),
            Some(closed)
        )
        .await
        .0,
        409
    );
}

async fn assert_decision_history_and_evidence(
    env: &ReviewEnv,
    app: &axum::Router,
    first: Uuid,
    second: Uuid,
) {
    let f = &env.f;
    let defer = format!("/api/reviews/decisions/{second}/defer");
    // X17/X18/X19 on the decision read.
    let path = format!("/api/reviews/decisions/{second}");
    let (code, view) = dashboard_call(app, &path, None).await;
    assert_eq!(code, 200, "{view}");
    assert_eq!(view["kind"], "review");
    assert_eq!(view["requested_by"]["user_id"], json!(f.actor));
    assert_eq!(view["submitted_at_ms"], NOW);
    assert_eq!(view["deferred_until_ms"], NOW + 20000);
    let previous = view["previous_responses"].as_array().unwrap();
    assert_eq!(previous.len(), 1, "{view}");
    assert_eq!(previous[0]["decision_id"], json!(first));
    assert_eq!(previous[0]["outcome"], "reject");
    assert_eq!(previous[0]["has_comment"], true);
    assert_eq!(previous[0]["responded_by"]["user_id"], json!(f.actor));
    assert_eq!(
        view["changes_since_previous"]["previous_decision_id"],
        json!(first)
    );
    assert_eq!(view["changes_since_previous"]["changes"], json!([]));
    assert!(
        view["what_happens_next"]
            .as_str()
            .unwrap()
            .contains("deferred")
    );
    let choices: Vec<_> = view["choices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["id"].as_str().unwrap(), c["final"].as_bool().unwrap()))
        .collect();
    assert_eq!(
        choices,
        [
            ("approve", true),
            ("request_changes", true),
            ("defer", false)
        ]
    );
    let evidence = view["evidence"].as_array().unwrap();
    let result = evidence
        .iter()
        .find(|e| e["evidence_id"] == "result_record")
        .unwrap();
    let report = env.report.report_id;
    assert!(
        result["link"]["href"]
            .as_str()
            .unwrap()
            .starts_with(&format!("/results/{report}/revisions/"))
    );
    assert!(result["viewed_at_ms"].is_null());
    assert!(
        evidence
            .iter()
            .find(|e| e["evidence_id"] == "task_context")
            .unwrap()["link"]["href"]
            == format!("/work/{}", env.prepared.subject().task.task_id)
    );
    let viewed = format!("/api/reviews/decisions/{second}/evidence/result_record/viewed");
    let stale = json!({"ref_digest":"0".repeat(64)});
    assert_eq!(dashboard_call(app, &viewed, Some(stale)).await.0, 409);
    let missing = format!("/api/reviews/decisions/{second}/evidence/nope/viewed");
    let digest = json!({"ref_digest":result["ref"]["digest"]});
    assert_eq!(
        dashboard_call(app, &missing, Some(digest.clone())).await.0,
        404
    );
    let (code, seen) = dashboard_call(app, &viewed, Some(digest.clone())).await;
    assert_eq!(code, 200, "{seen}");
    assert_eq!(seen["viewed_at_ms"], NOW);
    f.time.store((NOW + 5) as i64, Ordering::SeqCst);
    assert_eq!(
        dashboard_call(app, &viewed, Some(digest)).await.1["viewed_at_ms"],
        NOW
    );
    let (_, view) = dashboard_call(app, &path, None).await;
    let result = view["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["evidence_id"] == "result_record")
        .unwrap()
        .clone();
    assert_eq!(result["viewed_at_ms"], NOW);
    // Clearing a deferral restores the plain pending view.
    let clear =
        json!({"operation_id":Uuid::new_v4(),"expected_decision_revision":1,"until_ms":null});
    assert_eq!(dashboard_call(app, &defer, Some(clear)).await.0, 200);
    assert!(dashboard_call(app, &path, None).await.1["deferred_until_ms"].is_null());
}
