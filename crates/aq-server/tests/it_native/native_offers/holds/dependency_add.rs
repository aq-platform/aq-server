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
