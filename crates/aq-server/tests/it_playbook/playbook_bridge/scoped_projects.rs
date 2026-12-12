use super::*;
use aq_server::playbooks::{
    driver::Driver,
    inspection::{PageQuery, RunsQuery},
};

#[tokio::test]
async fn caller_projects_admit_and_inspect_independently_and_missing_is_404() {
    let e = setup().await;
    let pool = e.f.db.pool().await;
    let home = e.service.namespace.project_id;
    let other = Uuid::new_v4();
    let other_workspace = Uuid::new_v4();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) SELECT $2,revision,jsonb_set(jsonb_set(binding,'{project_id}',to_jsonb($2::uuid)),'{graph_workspace_id}',to_jsonb($3::uuid)),validated_at_ms,binding_observation FROM project_execution_bindings WHERE project_id=$1")
        .bind(home).bind(other).bind(other_workspace).execute(&pool).await.unwrap();
    let driver = Driver::start(
        e.service.clone(),
        aq_playbook_host::Limits::default(),
        protected_factory(source_url(&e)),
    )
    .await
    .unwrap();
    let artifact = pure_artifact();
    driver.install(artifact.clone()).await.unwrap();
    let activation = driver
        .activate("pure".into(), artifact.digest, e.grant, 1)
        .await
        .unwrap();
    let mut runs = Vec::new();
    for project in [home, other] {
        let request = PrepareRequest {
            request_id: Uuid::new_v4(),
            grant_id: e.grant,
            grant_revision: 1,
            binding: "pure".into(),
            expected_activation_revision: activation["revision"].as_u64().unwrap(),
            entry: "main".into(),
            input: serde_json::Value::Null,
        };
        driver
            .service
            .prepare_for_project(e.f.actor, request.clone(), project)
            .await
            .unwrap();
        let admitted = driver
            .admission(e.f.actor, request.request_id, false)
            .await
            .unwrap();
        runs.push(admitted.receipt.unwrap().run_id);
    }
    for (index, project) in [home, other].into_iter().enumerate() {
        let page = driver
            .inspect_runs(
                e.f.actor,
                RunsQuery {
                    project_id: Some(project),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(page.namespace.project_id, project);
        assert_eq!(
            page.items.iter().map(|r| &r.id).collect::<Vec<_>>(),
            vec![&runs[index]]
        );
        driver
            .inspect_run_timeline(
                e.f.actor,
                runs[index].clone(),
                PageQuery {
                    project_id: Some(project),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            driver
                .inspect_run_timeline(
                    e.f.actor,
                    runs[1 - index].clone(),
                    PageQuery {
                        project_id: Some(project),
                        ..Default::default()
                    }
                )
                .await,
            Err(Error::Forbidden)
        ));
    }
    let missing = Uuid::new_v4();
    let error = driver
        .inspect_runs(
            e.f.actor,
            RunsQuery {
                project_id: Some(missing),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    use axum::response::IntoResponse;
    assert_eq!(
        error.into_response().status(),
        axum::http::StatusCode::NOT_FOUND
    );
    let missing_request = PrepareRequest {
        request_id: Uuid::new_v4(),
        grant_id: e.grant,
        grant_revision: 1,
        binding: "pure".into(),
        expected_activation_revision: activation["revision"].as_u64().unwrap(),
        entry: "main".into(),
        input: serde_json::Value::Null,
    };
    let error = driver
        .service
        .prepare_for_project(e.f.actor, missing_request, missing)
        .await
        .err()
        .unwrap();
    assert_eq!(
        error.into_response().status(),
        axum::http::StatusCode::NOT_FOUND
    );
    driver.stop().await.unwrap();
}
