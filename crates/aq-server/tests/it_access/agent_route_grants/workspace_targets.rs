use super::*;

async fn seed(e: &Env, project: Uuid, repository: Uuid, permissions: Value, enabled: bool) {
    let workspace = &e.binding["workspace_id"];
    let binding = json!({
        "schema_version":1,"project_id":project,"name":"Shared source","enabled":enabled,
        "repository_id":repository,"repository_binding_generation":1,
        "repository_adapter_reference":"aq.git.configured","graph_adapter_reference":"aq.graph.configured",
        "graph_workspace_id":workspace,"allowed_node_ids":[],"allowed_worker_groups":[],
        "allowed_environments":[],"policy":{"identity":"policy","revision":"1","digest":"b".repeat(64)},
        "context":[],"ceilings":{"permissions":permissions,"context_bytes":8192,"wall_time_ms":60000,
        "memory_bytes":268435456,"cpu_millis":60000,"process_limit":8,"cost_limit_microunits":null,
        "currency":null,"require_hard_cost_enforcement":false}
    });
    // Keep this fixture checked against the actual wire type.
    serde_json::from_value::<aq_project_policy::ProjectBinding>(binding.clone()).unwrap();
    let observation = json!({
        "repository_id":repository,"graph_workspace_id":workspace,
        "repository_adapter_reference":"aq.git.configured","graph_adapter_reference":"aq.graph.configured",
        "repository":"verified","graph":"verified","repository_generation":1,
        "observed_at_ms":1,"expires_at_ms":2
    });
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,$3)")
        .bind(project).bind(binding).bind(observation).execute(&e.pool).await.unwrap();
}

#[tokio::test]
async fn listing_matches_requests_in_both_directions_and_exposes_only_metadata() {
    let e = setup_with(Some(
        json!([{"operation":"task.workspace.request","scope":"task:self"}]),
    ))
    .await;
    let home: Uuid = serde_json::from_value(e.binding["project_id"].clone()).unwrap();
    let task: Uuid = serde_json::from_value(e.binding["task_id"].clone()).unwrap();
    let home_repo = Uuid::new_v4();
    seed(&e, home, home_repo, json!([]), true).await;
    let mut expected = Vec::new();
    for (operation, enabled, alias) in [
        ("read", true, false),
        ("write", true, false),
        ("request", true, false),
        ("read", false, false),
        ("write", true, true),
        ("none", true, false),
    ] {
        let project = Uuid::new_v4();
        let repository = if alias { home_repo } else { Uuid::new_v4() };
        seed(&e, project, repository, json!([{
            "operation":format!("workspace.share.{}", if operation == "none" { "read" } else { operation }),
            "scope_reference":format!("project:{}", if operation == "none" { Uuid::new_v4() } else { home })
        }]), enabled).await;
        // An already retained base makes requests deterministic, without a Git peer.
        sqlx::query("INSERT INTO task_workspace_sources(home_project_id,task_id,target_project_id,project_revision,repository_id,binding_generation,commit_oid,access,state) VALUES($1,$2,$3,1,$4,1,$5,'read','approved')")
            .bind(home).bind(task).bind(project).bind(repository).bind("a".repeat(40)).execute(&e.pool).await.unwrap();
        sqlx::query("INSERT INTO repository_onboardings(operation_id,actor_id,request_digest,project_id,repository_id,step,state,created_at_ms,updated_at_ms) VALUES($1,$2,$3,$4,$5,'bound',$6,1,1)")
            .bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind("b".repeat(64)).bind(project).bind(repository)
            .bind(json!({"binding_generation":1,"request":{"github":{"owner":"example","name":"source"}},"default_branch":"main"}))
            .execute(&e.pool).await.unwrap();
        // A sharing grant scoped to another home project grants this task nothing.
        expected.push((project, enabled && !alias && operation != "none", operation));
    }
    let unavailable = Uuid::new_v4();
    seed(
        &e,
        unavailable,
        Uuid::new_v4(),
        json!([{
            "operation":"workspace.share.write","scope_reference":format!("project:{home}")
        }]),
        true,
    )
    .await;
    expected.push((unavailable, false, "write"));
    expected.push((home, false, "none"));
    expected.push((Uuid::new_v4(), false, "none"));
    let (status, listing) = structured(&e, "/v1/agent/workspace/targets", &json!({})).await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    for selector in [
        json!({"task_id":Uuid::new_v4()}),
        json!({"project_id":Uuid::new_v4()}),
    ] {
        let (status, _) = structured(&e, "/v1/agent/workspace/targets", &selector).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let items = listing["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "{listing}");
    for item in items {
        assert_eq!(item["label"], "Shared source");
        assert_eq!(item["repository"], "example/source");
        assert_eq!(item["default_branch"], "main");
        assert_eq!(
            item.as_object().unwrap().len(),
            5,
            "no binding or private configuration"
        );
    }
    for (project, allowed, operation) in expected {
        for access in ["read", "write"] {
            let listed = items.iter().any(|item| {
                item["project_id"] == json!(project)
                    && item["access"].as_array().unwrap().contains(&json!(access))
            });
            assert_eq!(listed, allowed && (access == "read" || operation != "read"));
            let (status, response) = structured(
                &e,
                WORKSPACE_ROUTE,
                &json!({"target_project_id":project,"access":access}),
            )
            .await;
            assert_eq!(
                status.is_success(),
                listed,
                "{project} {access}: {response}"
            );
            if !listed {
                assert!(
                    response["message"]
                        .as_str()
                        .unwrap()
                        .contains("task.workspace.targets"),
                    "{response}"
                );
            }
        }
    }
    // A write request cannot be downgraded by requesting read again. Discovery
    // follows the same task-specific restriction, even though sharing allows read.
    let (_, after) = structured(&e, "/v1/agent/workspace/targets", &json!({})).await;
    assert_eq!(
        after["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["access"] == json!(["write"]))
            .count(),
        2
    );
    for item in after["items"].as_array().unwrap() {
        if item["access"] == json!(["write"]) {
            let (status, _) = structured(
                &e,
                WORKSPACE_ROUTE,
                &json!({"target_project_id":item["project_id"],"access":"read"}),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
    }
}
