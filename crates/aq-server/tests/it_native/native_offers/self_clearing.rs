//! Self-repair WS3 (P24, P6, P26): every task hold names what ends it (`task_holds.ends_on`)
//! and the poll ends it once that event has happened, without an owner. A retry-budget hold ends
//! when its count is under `max_attempts` or the task gets new input, a quarantine when the task gets new input, the never-granted hold when a
//! node's build changes or the task changes, and a pause only on `task.resume`. An owner retry
//! still ends any hold but a pause.
use super::holds::{
    attempts, budget_held, failed_once, hold_rows, nothing_offered, offered_tasks, owner_action,
    owner_actions, retry, second_slot, system_comments,
};
use crate::common::native_offer::{self, Case, pin_policy, poll, poll_offered};
use aq_machine_control::holds;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

async fn ends_on(c: &Case) -> Value {
    sqlx::query_scalar("SELECT ends_on FROM task_holds_current WHERE task_id=$1")
        .bind(c.env.lineage.task_id)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}
/// The poll's re-check of the case's task at Graph version `version`.
async fn recheck(c: &Case, version: u64) -> Option<String> {
    let (pool, task) = (&c.env.env.pool, c.env.lineage.task_id);
    let under = aq_server::profiled_execution::replacement::under_retry_limit(pool, task)
        .await
        .unwrap();
    holds::recheck(pool, task, version, under, (c.env.env.state.clock)()).await
}
/// The owner's comment on the case's task, marked as `input` or as a status note.
async fn comment(c: &Case, input: bool, body: &str) {
    let (operation_id, project_id) = (Uuid::new_v4(), c.env.lineage.project_id);
    let add = aq_task_comments::AddComment {
        operation_id,
        project_id,
        body: body.into(),
        input: Some(input),
    };
    let owner = aq_task_comments::Author::Owner {
        user_id: c.env.actor,
    };
    let (pool, at) = (&c.env.env.pool, (c.env.env.state.clock)());
    aq_task_comments::apply(pool, &add, c.env.lineage.task_id, &owner, !input, at)
        .await
        .unwrap();
}
async fn current(c: &Case) -> Option<holds::Current> {
    let (project, task) = (c.env.lineage.project_id, c.env.lineage.task_id);
    holds::current(&c.env.env.pool, project, task)
        .await
        .unwrap()
}
async fn override_actors(c: &Case) -> Vec<String> {
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let recorded = holds::overrides(&mut conn, c.env.lineage.task_id)
        .await
        .unwrap();
    recorded.into_iter().map(|o| o.actor).collect()
}
/// Holds a stays-until-the-event hold twice over (the first visit records what it saw).
async fn stays(c: &Case) {
    for _ in 0..2 {
        assert_eq!(recheck(c, 1).await, None);
    }
    assert!(current(c).await.is_some(), "nothing changed, so it stays");
}

#[tokio::test]
async fn raising_max_attempts_ends_a_retry_budget_hold_without_an_override() {
    let (mut c, _) = failed_once(Some(1)).await;
    let task = c.env.lineage.task_id;
    for _ in 0..2 {
        let (status, body) = poll(&c).await;
        native_offer::assembled(&c).await;
        assert_eq!(status, 200, "{body}");
        assert!(offered_tasks(&body).is_empty(), "{body}");
    }
    let on = ends_on(&c).await;
    assert_eq!(
        (&on["on"], &on["setting"], &on["value"]),
        (&json!("limit_or_input"), &json!("max_attempts"), &json!(1))
    );
    let shown = super::holds::work(&c, task).await;
    let held = (shown["reasons"].as_array().unwrap().iter())
        .find(|r| r["code"] == "task_held")
        .unwrap_or_else(|| panic!("{shown}"));
    assert_eq!(held["hold_reason"], "lineage_retry_budget_exhausted");
    stays(&c).await;
    pin_policy(&mut c, |p| p.max_attempts = 2).await;
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(offered_tasks(&body), [task], "{body}");
    let rows = hold_rows(&c, task).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].3.as_deref(), Some("ended"));
    assert!(override_actors(&c).await.is_empty(), "no override");
    let comments = system_comments(&c, task).await;
    assert!(
        comments
            .iter()
            .any(|(_, b)| b.contains("hold ended") && b.contains("max_attempts")),
        "{comments:?}"
    );
}

#[tokio::test]
async fn a_cost_budget_hold_ends_when_its_setting_changes() {
    let (mut c, _) = budget_held("lineage_cost_budget_exhausted").await;
    let on = ends_on(&c).await;
    assert_eq!(
        (on["on"].as_str(), on["setting"].as_str()),
        (Some("setting"), Some("max_cost_microunits"))
    );
    stays(&c).await;
    pin_policy(&mut c, |p| {
        p.max_cost_microunits = Some(9_000_000);
        p.currency = Some("USD".into());
    })
    .await;
    assert_eq!(
        recheck(&c, 1).await.as_deref(),
        Some("lineage_cost_budget_exhausted")
    );
    assert!(current(&c).await.is_none());
    assert!(override_actors(&c).await.is_empty());
}

#[tokio::test]
async fn a_policy_budget_hold_ends_when_its_count_is_under_max_attempts() {
    let code = "replacement_policy_retry_budget_exhausted";
    let (mut c, _) = budget_held(code).await;
    assert_eq!(ends_on(&c).await["setting"], "max_attempts");
    stays(&c).await;
    pin_policy(&mut c, |p| p.max_attempts = 3).await;
    assert_eq!(recheck(&c, 1).await.as_deref(), Some(code));
    assert!(current(&c).await.is_none());
}

/// Raising `max_attempts` and restoring it between two polls frees nothing (2026-12-22: it was
/// raised for 16 seconds, which ended four holds).
#[tokio::test]
async fn a_retry_budget_hold_ignores_a_setting_change_that_leaves_no_room() {
    let code = "lineage_retry_budget_exhausted";
    let (mut c, _) = budget_held(code).await;
    stays(&c).await;
    pin_policy(&mut c, |p| p.max_attempts = 5).await;
    pin_policy(&mut c, |p| p.max_attempts = 1).await;
    stays(&c).await;
    // Held although its count was under the Setting: a profile's own lower limit holds it.
    sqlx::query("UPDATE task_holds SET ends_on=ends_on||'{\"value\":2}' WHERE task_id=$1")
        .bind(c.env.lineage.task_id)
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    pin_policy(&mut c, |p| p.max_attempts = 3).await;
    stays(&c).await;
}

#[tokio::test]
async fn a_retry_budget_hold_ends_on_new_input_and_starts_the_budget_again() {
    let code = "lineage_retry_budget_exhausted";
    let (c, _) = budget_held(code).await;
    stays(&c).await;
    comment(&c, false, "hold kept, no change").await;
    stays(&c).await;
    assert!(override_actors(&c).await.is_empty(), "no budget is reset");
    comment(&c, true, "use the v2 endpoint").await;
    assert_eq!(recheck(&c, 1).await.as_deref(), Some(code));
    assert!(current(&c).await.is_none());
    assert_eq!(override_actors(&c).await, ["aq"], "the budget starts again");
    // Once per input: held again, the same input ends nothing.
    let d = holds::Decision {
        project: c.env.lineage.project_id,
        task: c.env.lineage.task_id,
        reason: code,
        seen: 1,
        attempt: None,
    };
    sqlx::query("DELETE FROM task_holds WHERE task_id=$1")
        .bind(c.env.lineage.task_id)
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    holds::hold(&c.env.env.pool, Some(d), (c.env.env.state.clock)()).await;
    let on = ends_on(&c).await;
    assert_eq!(on["on"], "limit_or_input");
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let now = holds::input_fingerprint(&mut conn, c.env.lineage.task_id);
    assert_eq!(on["input"], json!(now.await.unwrap()));
}

#[tokio::test]
async fn a_quarantine_ends_when_the_task_gets_new_input_and_stays_otherwise() {
    let (c, predecessor) = budget_held("stall_quarantined").await;
    let (task, pool) = (c.env.lineage.task_id, &c.env.env.pool);
    sqlx::query("INSERT INTO stall_quarantines(attempt_id,lineage_id,reason,escalation,held,action_id,created_at_ms) VALUES($1,$2,'test quarantine','owner','{}',$3,1)")
        .bind(predecessor).bind(task).bind(Uuid::new_v4()).execute(pool).await.unwrap();
    // The lineage's stall replacements were spent when it was quarantined.
    sqlx::query(
        "INSERT INTO stall_lineage_budgets(lineage_id,replacements,updated_at_ms) VALUES($1,1,1)",
    )
    .bind(task)
    .execute(pool)
    .await
    .unwrap();
    let spent = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM stall_lineage_budgets WHERE lineage_id=$1",
        )
        .bind(task)
        .fetch_one(pool)
    };
    assert_eq!(ends_on(&c).await["on"], "input");
    stays(&c).await;
    assert_eq!(spent().await.unwrap(), 1);
    // An agent's comment is not new input.
    let thread = aq_task_comments::Thread {
        project_id: c.env.lineage.project_id,
        task_id: task,
    };
    let at = (c.env.env.state.clock)();
    let agent = aq_task_comments::Author::Agent {
        session_id: Uuid::new_v4(),
        attempt_id: predecessor,
    };
    if aq_task_comments::add(pool, Uuid::new_v4(), thread, &agent, "still stuck", at)
        .await
        .is_ok()
    {
        assert_eq!(recheck(&c, 1).await, None, "an agent comment ends nothing");
    }
    comment(&c, false, "hold kept, no change").await;
    assert_eq!(recheck(&c, 1).await, None, "a status note ends nothing");
    assert!(override_actors(&c).await.is_empty());
    comment(&c, true, "the probe is fixed").await;
    assert_eq!(recheck(&c, 1).await.as_deref(), Some("stall_quarantined"));
    assert!(current(&c).await.is_none());
    assert_eq!(override_actors(&c).await, ["aq"]);
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        !aq_profiled_state::replacement_sql::lineage_quarantined(&mut conn, task)
            .await
            .unwrap(),
        "the quarantine is released with the hold"
    );
    assert_eq!(
        spent().await.unwrap(),
        0,
        "the release gives the lineage its stall replacements again"
    );
}

#[tokio::test]
async fn the_never_granted_hold_ends_on_a_task_edit() {
    let code = "never_granted_retry_bound_exhausted";
    let (c, _) = budget_held(code).await;
    assert_eq!(ends_on(&c).await["on"], "fleet_or_input");
    stays(&c).await;
    assert_eq!(
        recheck(&c, 2).await.as_deref(),
        Some(code),
        "the Graph version moved"
    );
    assert!(current(&c).await.is_none());
    assert_eq!(override_actors(&c).await, ["aq"]);
}

#[tokio::test]
async fn the_never_granted_hold_ends_on_a_new_worker_build_and_an_owner_retry_still_ends_it() {
    let code = "never_granted_retry_bound_exhausted";
    let (mut c, _) = budget_held(code).await;
    stays(&c).await;
    let pool = &c.env.env.pool;
    let build: String = sqlx::query_scalar("SELECT worker_version FROM nodes WHERE id=$1")
        .bind(c.env.env.node)
        .fetch_one(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET worker_version=worker_version||'-next' WHERE id=$1")
        .bind(c.env.env.node)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(recheck(&c, 1).await.as_deref(), Some(code));
    assert!(current(&c).await.is_none());
    sqlx::query("UPDATE nodes SET worker_version=$2 WHERE id=$1")
        .bind(c.env.env.node)
        .bind(build)
        .execute(pool)
        .await
        .unwrap();
    // A second hold, ended by the owner instead.
    let (pool, at) = (c.env.env.pool.clone(), (c.env.env.state.clock)());
    sqlx::query("DELETE FROM task_holds WHERE task_id=$1")
        .bind(c.env.lineage.task_id)
        .execute(&pool)
        .await
        .unwrap();
    let d = holds::Decision {
        project: c.env.lineage.project_id,
        task: c.env.lineage.task_id,
        reason: code,
        seen: 1,
        attempt: None,
    };
    holds::hold(&pool, Some(d), at).await;
    assert!(current(&c).await.is_some());
    owner_actions(&mut c).await;
    let (status, body) = retry(&c, Uuid::new_v4(), Some("the node is back")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert!(current(&c).await.is_none());
}

fn change(c: &Case, kind: &str, operation: Uuid, reason: Option<&str>) -> Value {
    let (task, project) = (c.env.lineage.task_id, c.env.lineage.project_id);
    let mut action = json!({"operation_id":operation,"kind":kind,
        "subject":{"type":"task","id":task,"revision":"1"},"expected_versions":{"task":"1"},
        "payload":{"operation_id":operation,"project_id":project,"expected_version":"1"}});
    if let Some(reason) = reason {
        action["reason"] = reason.into();
    }
    action
}

/// `task.pause` holds a task whose attempt is still running: the attempt keeps its claim, no
/// replacement starts, an owner retry and every re-check leave the pause in place, and only
/// `task.resume` ends it.
#[tokio::test]
async fn a_pause_ends_only_on_resume() {
    let (mut c, _) = budget_held("lineage_retry_budget_exhausted").await;
    let task = c.env.lineage.task_id;
    owner_actions(&mut c).await;
    // A pause needs a reason and the task's version.
    let (status, body) = owner_action(&c, change(&c, "task.pause", Uuid::new_v4(), None)).await;
    assert_ne!(body["data"]["disposition"], "confirmed", "{status} {body}");
    let mut stale = change(&c, "task.pause", Uuid::new_v4(), Some("hold on"));
    stale["expected_versions"]["task"] = "7".into();
    stale["subject"]["revision"] = "7".into();
    stale["payload"]["expected_version"] = "7".into();
    let (_, body) = owner_action(&c, stale).await;
    assert_ne!(body["data"]["disposition"], "confirmed", "{body}");
    let operation = Uuid::new_v4();
    for _ in 0..2 {
        let (status, body) = owner_action(
            &c,
            change(&c, "task.pause", operation, Some("rework the plan")),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    }
    let (status, conflict) = owner_action(
        &c,
        change(&c, "task.pause", operation, Some("a different reason")),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{conflict}");
    assert_eq!(
        hold_rows(&c, task)
            .await
            .iter()
            .filter(|r| r.0 == "paused")
            .count(),
        1,
        "replay and conflicting reuse must not create another hold"
    );
    let held = current(&c).await.unwrap();
    assert_eq!(held.reason, "paused");
    assert_eq!(
        held.ends_on,
        json!({"on":"command","command":"task.resume"})
    );
    let shown = super::holds::work(&c, task).await;
    let reason = (shown["reasons"].as_array().unwrap().iter())
        .find(|r| r["code"] == "task_held")
        .unwrap_or_else(|| panic!("{shown}"));
    assert_eq!(reason["hold_reason"], "paused");
    let comments = system_comments(&c, task).await;
    assert!(
        comments
            .iter()
            .any(|(_, b)| b.contains("paused this task: rework the plan")),
        "{comments:?}"
    );
    // An owner retry does not end a pause.
    let _ = retry(&c, Uuid::new_v4(), Some("more budget")).await;
    assert_eq!(current(&c).await.unwrap().reason, "paused");
    for version in [1, 2] {
        assert_eq!(recheck(&c, version).await, None);
    }
    second_slot(&c).await;
    nothing_offered(&c).await;
    assert_eq!(attempts(&c).await, 1, "no attempt starts while paused");

    let operation = Uuid::new_v4();
    for _ in 0..2 {
        let (status, body) = owner_action(
            &c,
            change(&c, "task.resume", operation, Some("plan is fixed")),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    }
    let (status, body) = owner_action(
        &c,
        change(&c, "task.resume", operation, Some("changed release reason")),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body}");
    assert!(
        current(&c).await.is_none_or(|h| h.reason != "paused"),
        "the pause ended"
    );
    let rows = hold_rows(&c, task).await;
    assert!(
        rows.iter()
            .any(|r| r.0 == "paused" && r.3.as_deref() == Some("ended")),
        "{rows:?}"
    );
}

/// Pausing admission leaves an already started attempt's authority and claim intact.
#[tokio::test]
async fn a_pause_does_not_stop_a_running_attempt() {
    let (mut c, offer) = native_offer::published().await;
    let attempt = super::lost::running(&mut c, &offer).await;
    owner_actions(&mut c).await;
    let before: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    let (status, body) = owner_action(
        &c,
        change(
            &c,
            "task.pause",
            Uuid::new_v4(),
            Some("finish the current attempt only"),
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert!(super::holds::holds_claim(&c, attempt).await);
    let after: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(before, after);
    second_slot(&c).await;
    nothing_offered(&c).await;
    assert_eq!(attempts(&c).await, 1);
}

/// A pause before the task's first attempt names no attempt and keeps every offer away.
#[tokio::test]
async fn a_task_paused_before_its_first_attempt_is_not_offered_until_resumed() {
    let mut c = native_offer::setup().await;
    owner_actions(&mut c).await;
    let task = c.env.lineage.task_id;
    let (status, body) = owner_action(
        &c,
        change(&c, "task.pause", Uuid::new_v4(), Some("not yet")),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert_eq!(current(&c).await.unwrap().attempt_id, None);
    for name in ["task.show", "task.admission.inspect"] {
        let shown = owner_read(&c, name).await;
        let hold = if name == "task.show" {
            &shown["data"]["admission_hold"]
        } else {
            assert_eq!(shown["data"]["admission"]["state"], "excluded", "{shown}");
            assert_eq!(
                shown["data"]["admission"]["reason"]["code"], "task_held",
                "{shown}"
            );
            &shown["data"]["admission"]["reason"]
        };
        assert_eq!(hold["hold_reason"], "paused", "{shown}");
        let message = hold["message"].as_str().unwrap();
        assert!(
            message.contains(&format!("owner {}", c.env.actor)),
            "{shown}"
        );
        assert!(message.contains("not yet"), "{shown}");
        assert!(
            hold["ends_on"].as_str().unwrap().contains("task.resume"),
            "{shown}"
        );
    }
    assert_eq!(
        super::holds::swarm(&c).await,
        [(c.env.lineage.project_id, "paused".into(), 1)]
    );
    // The database fence applies to every worker, including an admission selected before
    // the pause was recorded. No worker-local routing cache can bypass it.
    for node in [c.env.env.node, Uuid::new_v4()] {
        sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at) VALUES($1,'pause-worker',$1::text,'test',1,now()) ON CONFLICT DO NOTHING")
            .bind(node).execute(&c.env.env.pool).await.unwrap();
        let insert = sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES(gen_random_uuid(),$1,$2,gen_random_uuid(),gen_random_uuid(),true,'{}')")
            .bind(task).bind(node).execute(&c.env.env.pool).await;
        assert!(
            matches!(insert, Err(sqlx::Error::Database(ref e)) if e.code().as_deref()==Some("23514") && e.message().contains("task hold")),
            "{insert:?}"
        );
    }
    assert_eq!(attempts(&c).await, 0);
    let now = (c.env.env.state.clock)().timestamp_millis();
    let digest = aq_playbook_domain::supervisor_digest::store::gather(
        &c.env.env.pool,
        now,
        &Default::default(),
        aq_playbook_domain::supervisor_digest::WorkerScope {
            projects: &c.env.env.state.config.projects,
            offline_after_secs: 60,
            #[cfg(feature = "project_environments")]
            boot: None,
        },
    )
    .await
    .unwrap();
    let held = digest.holds.iter().find(|h| h.task == task).unwrap();
    assert_eq!(held.reason, "paused");
    assert_eq!(held.attempt, None);
    assert!(held.cause.as_deref().unwrap().contains("not yet"));
    let settings = aq_playbook_domain::supervisor_digest::Settings {
        limits: Default::default(),
        longest_merge_queue_wait_ms: 0,
    };
    let scope = aq_playbook_domain::supervisor_digest::Scope::Project(c.env.lineage.project_id);
    let findings = aq_playbook_domain::supervisor_digest::compose(scope, now, &settings, &digest);
    let rendered = aq_playbook_domain::supervisor_digest::render(scope, now, &findings);
    assert!(
        rendered.contains("paused") && rendered.contains("not yet"),
        "{rendered}"
    );
    assert!(
        rendered.contains(&format!("owner {}", c.env.actor)),
        "{rendered}"
    );
    for _ in 0..2 {
        let (status, body) = poll(&c).await;
        native_offer::assembled(&c).await;
        assert_eq!(status, 200, "{body}");
        assert!(offered_tasks(&body).is_empty(), "{body}");
    }
    let (status, body) =
        owner_action(&c, change(&c, "task.resume", Uuid::new_v4(), Some("go"))).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(offered_tasks(&body), [task], "{body}");
    assert_eq!(attempts(&c).await, 1);
    assert!(
        owner_read(&c, "task.show").await["data"]
            .get("admission_hold")
            .is_none()
    );
}

async fn owner_read(c: &Case, name: &str) -> Value {
    let request = json!({"params":{"project_id":c.env.lineage.project_id,
        "task_id":c.env.lineage.task_id}});
    let response = aq_server::build_admin_router(c.env.env.state.clone())
        .oneshot(
            axum::http::Request::post(format!("/api/v1/commands/{name}"))
                .header("x-aq-dev-email", "owner@localhost")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(request.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(status, 200, "{body}");
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../../protocol/human-graph/v1/schema.json"
    ))
    .unwrap();
    assert!(
        aq_agent_api::check(&schema, &schema, &body),
        "schema: {body}"
    );
    body
}

/// A project supervisor pauses its own project's task; one of another project is refused.
#[tokio::test]
async fn a_project_supervisor_pauses_its_own_task_and_not_another_projects() {
    let mut c = native_offer::setup().await;
    owner_actions(&mut c).await;
    let (task, project) = (c.env.lineage.task_id, c.env.lineage.project_id);
    let (state, pool) = (&c.env.env.state, &c.env.env.pool);
    let request = json!({"operation_id":Uuid::new_v4(),"reason":"supervisor pause",
        "params":{"project_id":project,"task_id":task,"expected_version":"1"}});
    let sibling = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_execution_bindings
         (project_id,revision,binding,validated_at_ms,binding_observation)
         VALUES ($1,1,jsonb_build_object('enabled',true,'repository_id',$2::text,
                                         'repository_binding_generation',1),1,'{}')",
    )
    .bind(sibling)
    .bind(Uuid::new_v4().to_string())
    .execute(pool)
    .await
    .unwrap();
    let other = crate::common::supervisor::supervisor_token(state, pool, Some(sibling)).await;
    let (status, body) = command(&c, &other, "task.pause", &request).await;
    assert!(status.is_client_error(), "{status} {body}");
    assert!(current(&c).await.is_none());
    let own = crate::common::supervisor::supervisor_token(state, pool, Some(project)).await;
    let (status, body) = command(&c, &own, "task.pause", &request).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert_eq!(current(&c).await.unwrap().reason, "paused");
}

async fn command(
    c: &Case,
    token: &str,
    name: &str,
    request: &Value,
) -> (axum::http::StatusCode, Value) {
    let state = c.env.env.state.clone();
    let machine = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state),
    );
    let res = machine
        .oneshot(
            axum::http::Request::post(format!("/api/v1/commands/{name}"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(request.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// P27: an owner question the task's attempt asked, pending.
pub(super) async fn ask(c: &Case, attempt: Uuid) -> Uuid {
    let l = &c.env.lineage;
    let now = (c.env.env.state.clock)().timestamp_millis();
    sqlx::query_scalar(
        "INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,project_id,
            workspace_id,task_id,session,attempt_generation,question,question_digest,
            subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms)
         VALUES(gen_random_uuid(),$1,gen_random_uuid(),$2,$3,$4,$5,'{}',1,
            'Which schema may I migrate?',$6,'1',1,'pending',$7,gen_random_uuid(),$8)
         RETURNING decision_id",
    )
    .bind(attempt)
    .bind(c.env.env.node)
    .bind(l.project_id)
    .bind(l.workspace_id)
    .bind(l.task_id)
    .bind("b".repeat(64))
    .bind(now + 3_600_000)
    .bind(now)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap()
}
async fn answer(c: &Case, decision: Uuid) {
    sqlx::query(
        "UPDATE question_decisions SET state='answered',answer='The disposable one',answered_by=$2,
            answer_operation_id=gen_random_uuid(),receipt_digest=$3,answered_at_ms=$4,
            delivery='{\"kind\":\"wait\"}'
         WHERE decision_id=$1",
    )
    .bind(decision)
    .bind(c.env.actor)
    .bind("c".repeat(64))
    .bind((c.env.env.state.clock)().timestamp_millis())
    .execute(&c.env.env.pool)
    .await
    .unwrap();
}
async fn assessed(c: &Case) -> aq_server::profiled_execution::replacement::Assessment {
    let now = (c.env.env.state.clock)().timestamp_millis() as u64;
    aq_server::profiled_execution::replacement::assess_task(
        &c.env.env.state,
        c.env.lineage.task_id,
        now,
    )
    .await
    .unwrap()
}
fn question_pending(a: &aq_server::profiled_execution::replacement::Assessment) -> bool {
    use aq_server::profiled_execution::replacement::{Assessment, OWNER_QUESTION_PENDING};
    *a == Assessment::Blocked(OWNER_QUESTION_PENDING)
}

/// P27, first case: the attempt asked the owner a question and ended; its claim is released.
/// No offer is published while the question is pending, and the answer makes the task
/// eligible again.
#[tokio::test]
async fn an_attempt_that_asked_the_owner_parks_its_task_until_the_answer() {
    let (c, predecessor) = failed_once(None).await;
    let task = c.env.lineage.task_id;
    let decision = ask(&c, predecessor).await;
    assert!(question_pending(&assessed(&c).await));
    for _ in 0..2 {
        let (status, body) = poll(&c).await;
        native_offer::assembled(&c).await;
        assert_eq!(status, 200, "{body}");
        assert!(offered_tasks(&body).is_empty(), "{body}");
    }
    assert_eq!(attempts(&c).await, 1);
    let shown = super::holds::work(&c, task).await;
    assert!(
        (shown["reasons"].as_array().unwrap().iter())
            .any(|r| r["code"] == "owner_question_pending" && r["decision_id"] == json!(decision)),
        "{shown}"
    );
    answer(&c, decision).await;
    assert!(!question_pending(&assessed(&c).await));
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(offered_tasks(&body), [task], "{body}");
}

/// P27, second case: a settlement rework follows the attempt's blocked result while its
/// question is pending. The stopped attempt keeps its claim and nothing is offered until the
/// answer; the answer ends the park.
#[tokio::test]
async fn a_rework_after_a_blocked_result_with_a_pending_question_waits_for_the_answer() {
    let c = native_offer::setup().await;
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let predecessor = super::handoff::sole_offer(&body)
        .offered
        .lifecycle_binding
        .attempt_id;
    native_offer::fail(&c, predecessor).await;
    let pool = c.env.env.pool.clone();
    let report = Uuid::new_v4();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    // Synthetic rows of the result owner, as `fail` writes the stop's.
    sqlx::query("INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,report_bytes,report_digest,receipt_bytes,outcome_artifact_id) VALUES($1,$2,$3,$4,$5,encode(sha256($5),'hex'),'{}'::bytea,$4)")
        .bind(report).bind(predecessor).bind(c.env.env.node).bind(Uuid::new_v4())
        .bind(br#"{"outcome":"blocked"}"#.as_slice()).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO profiled_result_heads VALUES($1,$2)")
        .bind(predecessor)
        .bind(report)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let decision = ask(&c, predecessor).await;
    super::holds::record_delivery_return_settlement(&pool, predecessor, report).await;
    assert!(question_pending(&assessed(&c).await));
    second_slot(&c).await;
    nothing_offered(&c).await;
    assert_eq!(attempts(&c).await, 1);
    assert!(question_pending(&assessed(&c).await), "still parked");
    answer(&c, decision).await;
    let after = assessed(&c).await;
    assert!(!question_pending(&after), "{after:?}");
}
