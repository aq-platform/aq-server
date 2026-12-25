use super::*;
use serde_json::json;

async fn can_add(c: &Case) -> bool {
    use aq_human_work::cross_project::{Page, bindings};
    let (task, project) = (c.env.lineage.task_id, c.env.lineage.project_id);
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let scope = bindings(&mut conn, &[project])
        .await
        .unwrap()
        .remove(&project)
        .unwrap();
    let page: Page = serde_json::from_value(json!({
        "task_id":task,"version":"1","can_add":true,"items":[],"next_cursor":null
    }))
    .unwrap();
    page.response(&mut conn, &scope, project, Some(task))
        .await
        .unwrap()["can_add"]
        .as_bool()
        .unwrap()
}

#[tokio::test]
async fn finished_holders_accept_dependencies_and_next_admission_waits() {
    for cross in [false, true] {
        for result_ready in [false, true] {
            let (mut c, _git, predecessor, report) = delivery_retry_case("checks_failed").await;
            let (task, project) = (c.env.lineage.task_id, c.env.lineage.project_id);
            record_delivery_return_settlement(&c.env.env.pool, predecessor, report).await;
            if result_ready {
                let mut tx = c.env.env.pool.begin().await.unwrap();
                sqlx::query(
                    "SELECT set_config('aq.settlement_owner','aq.settlement-owner.auto.1',true)",
                )
                .execute(&mut *tx)
                .await
                .unwrap();
                sqlx::query("UPDATE profiled_auto_settlements SET disposition='held',reason='delivery_result_not_deliverable' WHERE report_id=$1")
                    .bind(report).execute(&mut *tx).await.unwrap();
                tx.commit().await.unwrap();
            }
            owner_actions(&mut c).await;
            c.metadata.lock().unwrap()["aq:project_id"] = json!(project);
            let expected = if result_ready {
                "result_ready"
            } else {
                "replacement_facts_ready"
            };
            assert!(
                can_add(&c).await,
                "a finished holder permits adding a blocker"
            );
            let readiness = work(&c, task).await;
            assert!(
                readiness["reasons"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["code"] == expected),
                "{readiness}"
            );
            let remote = Uuid::new_v4();
            if cross {
                sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
                    SELECT $2,revision,binding || jsonb_build_object('project_id',$2::uuid,'graph_workspace_id',$3::uuid),validated_at_ms,binding_observation
                    FROM project_execution_bindings WHERE project_id=$1")
                    .bind(project).bind(remote).bind(Uuid::new_v4()).execute(&c.env.env.pool).await.unwrap();
            }
            let token = crate::common::supervisor::supervisor_token(
                &c.env.env.state,
                &c.env.env.pool,
                Some(project),
            )
            .await;
            let name = if cross {
                "task.dependency.cross_project.add"
            } else {
                "task.dependency.add"
            };
            let mut request = json!({"operation_id":Uuid::new_v4(),"params":{
                "project_id":project,"task_id":task,"expected_version":"1",
                "blocker_id":c.second_task,"resume_held":false}});
            if cross {
                request["params"]["blocker_project_id"] = json!(remote);
            }
            let result = supervisor_command(&c, &token, name, &request).await;
            assert_eq!(result["data"]["disposition"], "confirmed", "{result}");
            assert!(holds_claim(&c, predecessor).await);
            let after = work(&c, task).await;
            assert!(
                after["reasons"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["code"] == expected),
                "{after}"
            );
            assert_eq!(c.edges.lock().unwrap().len(), 1);
            // Graph owns readiness: expose the newly committed edge as an open blocker.
            let blockers = if cross {
                &c.remote_blockers
            } else {
                &c.blockers
            };
            blockers.lock().unwrap().push((c.second_task, "active"));
            // Settlement returns the result for rework; its new blocker must gate replacement.
            record_delivery_return_settlement(&c.env.env.pool, predecessor, report).await;
            sqlx::query("UPDATE delivery_decisions SET decision='returned',update_from_main=false WHERE result_id=$1")
                .bind(report)
                .execute(&c.env.env.pool)
                .await
                .unwrap();
            nothing_offered(&c).await;
            assert_eq!(attempts(&c).await, 1);
            assert!(holds_claim(&c, predecessor).await);
            blockers.lock().unwrap()[0].1 = "completed";
            // Graph's cross-project dependency list reports the same remote task.
            for edge in c.cross_edges.lock().unwrap().iter_mut() {
                if edge.1 == c.second_task {
                    edge.2 = "completed";
                }
            }
            let successor = super::super::node_slots::offered(&c, 2).await;
            assert_eq!(successor.offered.offer.manifest.bindings.task_id, task);
            assert!(!holds_claim(&c, predecessor).await);
            assert_eq!(attempts(&c).await, 2);
        }
    }
}

#[tokio::test]
async fn dependency_refusals_name_the_holding_attempt() {
    let mut c = setup().await;
    let offered = super::super::node_slots::offered(&c, 1).await;
    let predecessor = offered.offered.offer.binding.attempt_id;
    owner_actions(&mut c).await;
    let (task, project, remote) = (
        c.env.lineage.task_id,
        c.env.lineage.project_id,
        Uuid::new_v4(),
    );
    c.metadata.lock().unwrap()["aq:project_id"] = json!(project);
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
        SELECT $2,revision,binding || jsonb_build_object('project_id',$2::uuid,'graph_workspace_id',$3::uuid),validated_at_ms,binding_observation
        FROM project_execution_bindings WHERE project_id=$1")
        .bind(project).bind(remote).bind(Uuid::new_v4()).execute(&c.env.env.pool).await.unwrap();
    let token = crate::common::supervisor::supervisor_token(
        &c.env.env.state,
        &c.env.env.pool,
        Some(project),
    )
    .await;
    let request = json!({"operation_id":Uuid::new_v4(),"params":{
        "project_id":project,"task_id":task,"expected_version":"1",
        "blocker_project_id":remote,"blocker_id":c.second_task}});
    assert!(
        !can_add(&c).await,
        "a live holder still prevents a cross-project add"
    );
    let result =
        supervisor_command(&c, &token, "task.dependency.cross_project.add", &request).await;
    assert_eq!(result["data"]["disposition"], "rejected", "{result}");
    assert_eq!(result["data"]["reason"], "task_held_by_attempt", "{result}");
    for name in ["task.dependency.add", "task.dependency.cross_project.add"] {
        let mut request = request.clone();
        request["operation_id"] = json!(Uuid::new_v4());
        request["params"]["resume_held"] = json!(true);
        if name == "task.dependency.add" {
            request["params"]
                .as_object_mut()
                .unwrap()
                .remove("blocker_project_id");
        }
        let result = supervisor_command(&c, &token, name, &request).await;
        assert_eq!(result["data"]["disposition"], "rejected", "{result}");
        assert!(
            result["data"]["reason"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "{result}"
        );
    }
    assert!(holds_claim(&c, predecessor).await);
    assert!(c.edges.lock().unwrap().is_empty());
}

/// Bind a second, synthetic project so a cross-project blocker resolves.
async fn remote_project(c: &Case, enabled: bool) -> Uuid {
    let (project, remote) = (c.env.lineage.project_id, Uuid::new_v4());
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
        SELECT $2,revision,binding || jsonb_build_object('project_id',$2::uuid,'graph_workspace_id',$3::uuid,'enabled',$4::boolean),validated_at_ms,binding_observation
        FROM project_execution_bindings WHERE project_id=$1")
        .bind(project).bind(remote).bind(Uuid::new_v4()).bind(enabled).execute(&c.env.env.pool).await.unwrap();
    remote
}

fn add_request(c: &Case, remote: Option<Uuid>) -> (&'static str, Value) {
    let (task, project) = (c.env.lineage.task_id, c.env.lineage.project_id);
    let mut request = json!({"operation_id":Uuid::new_v4(),"params":{
        "project_id":project,"task_id":task,"expected_version":"1",
        "blocker_id":c.second_task,"resume_held":false}});
    let Some(remote) = remote else {
        return ("task.dependency.add", request);
    };
    request["params"]["blocker_project_id"] = json!(remote);
    ("task.dependency.cross_project.add", request)
}

/// The stopped attempt's result, its delivery decision and the task's open holds.
async fn retained(
    c: &Case,
    report: Uuid,
) -> (Vec<u8>, Option<String>, Vec<(String, Option<String>)>) {
    let pool = &c.env.env.pool;
    let bytes =
        sqlx::query_scalar("SELECT report_bytes FROM profiled_result_reports WHERE report_id=$1")
            .bind(report)
            .fetch_one(pool)
            .await
            .unwrap();
    let decision = sqlx::query_scalar("SELECT decision FROM delivery_decisions WHERE result_id=$1")
        .bind(report)
        .fetch_optional(pool)
        .await
        .unwrap();
    let holds = sqlx::query_as(
        "SELECT reason,cleared_by FROM task_holds WHERE task_id=$1 ORDER BY held_at",
    )
    .bind(c.env.lineage.task_id)
    .fetch_all(pool)
    .await
    .unwrap();
    (bytes, decision, holds)
}

/// aq-dashboard 8a20122c (2026-12-24): a paused task held by its stopped, effects-reconciled
/// attempt, whose result is blocked (or not yet delivered) and has no delivery decision, refused
/// every dependency add with a bare conflict, and nothing would ever settle it. Both commands now
/// add the edge; the retained result, its (absent) delivery decision, the claim and the pause are
/// unchanged.
#[tokio::test]
async fn a_paused_task_whose_stopped_attempt_keeps_an_undelivered_result_accepts_dependencies() {
    for cross in [false, true] {
        for outcome in ["blocked", "success"] {
            let mut c = setup().await;
            let offered = super::super::node_slots::offered(&c, 1).await;
            let attempt = offered.offered.offer.binding.attempt_id;
            native_offer::fail(&c, attempt).await;
            let report = Uuid::new_v4();
            let mut tx = c.env.env.pool.begin().await.unwrap();
            sqlx::query("SET LOCAL session_replication_role=replica")
                .execute(&mut *tx)
                .await
                .unwrap();
            let bytes = format!(r#"{{"outcome":"{outcome}"}}"#);
            sqlx::query("INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,report_bytes,report_digest,receipt_bytes,outcome_artifact_id) VALUES($1,$2,$3,$4,$5,encode(sha256($5),'hex'),'{}'::bytea,$4)")
                .bind(report).bind(attempt).bind(c.env.env.node).bind(Uuid::new_v4()).bind(bytes.as_bytes()).execute(&mut *tx).await.unwrap();
            sqlx::query("INSERT INTO profiled_result_heads VALUES($1,$2)")
                .bind(attempt)
                .bind(report)
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            owner_actions(&mut c).await;
            let (task, project) = (c.env.lineage.task_id, c.env.lineage.project_id);
            c.metadata.lock().unwrap()["aq:project_id"] = json!(project);
            let pause = Uuid::new_v4();
            let (status, body) = owner_action(
                &c,
                json!({"operation_id":pause,"kind":"task.pause",
                "subject":{"type":"task","id":task,"revision":"1"},"expected_versions":{"task":"1"},
                "reason":"waiting for a prerequisite",
                "payload":{"operation_id":pause,"project_id":project,"expected_version":"1"}}),
            )
            .await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
            let before = retained(&c, report).await;
            assert_eq!(before.1, None, "no delivery decision");
            assert!(
                before
                    .2
                    .iter()
                    .any(|(r, cleared)| r == "paused" && cleared.is_none()),
                "{:?}",
                before.2
            );
            assert!(holds_claim(&c, attempt).await);
            assert!(
                can_add(&c).await,
                "the stopped holder permits adding a blocker"
            );
            let remote = if cross {
                Some(remote_project(&c, true).await)
            } else {
                None
            };
            let token = crate::common::supervisor::supervisor_token(
                &c.env.env.state,
                &c.env.env.pool,
                Some(project),
            )
            .await;
            let (name, request) = add_request(&c, remote);
            let result = supervisor_command(&c, &token, name, &request).await;
            assert_eq!(
                result["data"]["disposition"], "confirmed",
                "{name}: {result}"
            );
            assert_eq!(c.edges.lock().unwrap().len(), 1, "{name}");
            assert_eq!(retained(&c, report).await, before, "{name} {outcome}");
            assert!(holds_claim(&c, attempt).await, "the claim stays");
            assert_eq!(attempts(&c).await, 1);
        }
    }
}

/// Each refusal of `task.dependency.cross_project.add` names its typed reason, the blocking
/// subject and, when one exists, the command that settles it.
#[tokio::test]
async fn dependency_refusals_name_the_blocking_subject_and_settling_command() {
    let mut c = setup().await;
    let offered = super::super::node_slots::offered(&c, 1).await;
    let attempt = offered.offered.offer.binding.attempt_id;
    owner_actions(&mut c).await;
    let (task, project) = (c.env.lineage.task_id, c.env.lineage.project_id);
    c.metadata.lock().unwrap()["aq:project_id"] = json!(project);
    let token = crate::common::supervisor::supervisor_token(
        &c.env.env.state,
        &c.env.env.pool,
        Some(project),
    )
    .await;
    let refused = |result: &Value, reason: &str| {
        assert_eq!(result["data"]["disposition"], "rejected", "{result}");
        assert_eq!(result["data"]["reason"], reason, "{result}");
        assert_eq!(result["data"]["recovery"], "refresh_and_review", "{result}");
    };
    // A running holder: the attempt, settled by attempt.cancel.
    let remote = remote_project(&c, true).await;
    let (name, request) = add_request(&c, Some(remote));
    let result = supervisor_command(&c, &token, name, &request).await;
    refused(&result, "task_held_by_attempt");
    assert_eq!(
        result["data"]["blocking_refs"],
        json!([{"type":"execution_attempt","id":attempt}]),
        "{result}"
    );
    assert_eq!(
        result["data"]["settle_command"], "attempt.cancel",
        "{result}"
    );
    // The retained receipt replays the same explanation.
    let replay = supervisor_command(&c, &token, name, &request).await;
    assert_eq!(replay["data"], result["data"]);

    native_offer::fail(&c, attempt).await;
    // A blocker project with no binding: the blocker is named, nothing settles it here.
    let missing = Uuid::new_v4();
    let (name, request) = add_request(&c, Some(missing));
    let result = supervisor_command(&c, &token, name, &request).await;
    refused(&result, "blocker_not_visible");
    assert_eq!(
        result["data"]["blocking_refs"],
        json!([{"type":"project","id":missing},{"type":"task","id":c.second_task}]),
        "{result}"
    );
    assert!(result["data"].get("settle_command").is_none(), "{result}");
    // A disabled blocker project is named.
    let disabled = remote_project(&c, false).await;
    let (name, request) = add_request(&c, Some(disabled));
    let result = supervisor_command(&c, &token, name, &request).await;
    refused(&result, "project_disabled");
    assert_eq!(
        result["data"]["blocking_refs"],
        json!([{"type":"project","id":disabled}]),
        "{result}"
    );
    // Another edit holding the task's lock: busy, nothing changed.
    let mut other = c.env.env.pool.begin().await.unwrap();
    assert!(
        aq_human_work::cross_project::lock_task(&mut other, task)
            .await
            .unwrap()
    );
    let (name, request) = add_request(&c, Some(remote));
    let result = supervisor_command(&c, &token, name, &request).await;
    refused(&result, "busy");
    other.rollback().await.unwrap();
    assert!(c.edges.lock().unwrap().is_empty());
    // Once nothing blocks, the same edit is confirmed.
    let (name, request) = add_request(&c, Some(remote));
    let result = supervisor_command(&c, &token, name, &request).await;
    assert_eq!(result["data"]["disposition"], "confirmed", "{result}");
    assert!(result["data"].get("blocking_refs").is_none(), "{result}");
}
