use super::*;

const LIBRARY: &str = "/api/playbooks/library";

#[tokio::test]
async fn library_migration_copies_builtin_documents_and_preserves_legacy_records() {
    use aq_server::test_support::migrate_profile;

    // The migration renumbering script rewrites this constant on integration.
    const FORMAT: u32 = 284;
    let db = TestDb::create().await;
    let pool = db.pool().await;
    migrate_profile(&pool, FORMAT - 1).await.unwrap();
    sqlx::query(
        "UPDATE role_settings SET delivery_markdown='Delivery policy',
         routing_markdown='Routing policy' WHERE singleton",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,
         commands,events,capabilities,facts,revision,updated_at_ms)
         SELECT id,'builtin','aq.'||id,'project','Installed policy','playbook_call',
         '[]','[]','[]','[]',7,123 FROM unnest(ARRAY['delivery','routing']) AS id",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before: Vec<Value> =
        sqlx::query_scalar("SELECT to_jsonb(s) FROM playbook_sources s ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let settings: Value = sqlx::query_scalar("SELECT to_jsonb(r) FROM role_settings r")
        .fetch_one(&pool)
        .await
        .unwrap();

    migrate_profile(&pool, FORMAT).await.unwrap();
    let after: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(s)-'name'-'description_markdown' FROM playbook_sources s ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(after, before);
    let documents: Vec<(String, String)> =
        sqlx::query_as("SELECT id,description_markdown FROM playbook_sources ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        documents,
        vec![
            ("delivery".into(), "Delivery policy".into()),
            ("routing".into(), "Routing policy".into()),
        ]
    );
    let unchanged: Value = sqlx::query_scalar("SELECT to_jsonb(r) FROM role_settings r")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(unchanged, settings);
    assert_eq!(runs(&pool).await, 0);
}

fn api_without_database() -> Api {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://localhost/unused")
        .unwrap();
    let host = Host {
        pool,
        now: Arc::default(),
        reads_pool: false,
        engine: Arc::default(),
        stored: true,
        runner: None,
        reinstalls: None,
    };
    Api::new(&host)
}

#[cfg(not(feature = "scoped_playbooks"))]
#[tokio::test]
async fn library_routes_are_absent_without_the_flag() {
    let api = api_without_database();
    for (method, path) in [
        ("GET", LIBRARY),
        ("POST", LIBRARY),
        ("GET", "/api/playbooks/absent"),
        ("DELETE", "/api/playbooks/absent?expected_revision=1"),
        ("GET", "/api/playbooks/absent/description"),
        ("PUT", "/api/playbooks/absent/description"),
        ("POST", "/api/playbooks/absent/compiles"),
        ("GET", "/api/playbooks/absent/compiles"),
        ("GET", "/api/playbooks/absent/compiles/1/description"),
        ("POST", "/api/playbooks/absent/compiles/1/answer"),
        ("POST", "/api/playbooks/absent/compiles/1/restore"),
        ("GET", "/api/playbooks/absent/graph"),
    ] {
        assert_eq!(api.call(method, path, None).await.0, 404, "{method} {path}");
    }
}

#[cfg(feature = "scoped_playbooks")]
mod enabled {
    use super::*;

    #[tokio::test]
    async fn library_request_contract_has_no_kinds_or_permitted_command_lists() {
        let api = api_without_database();
        let body = json!({"name":"Notes","scope":{"kind":"server"},"purpose":"Notes"});
        for field in ["kind", "commands", "callees"] {
            let mut invalid = body.clone();
            invalid[field] = json!([]);
            assert_eq!(api.call("POST", LIBRARY, Some(invalid)).await.0, 422);
        }
        assert_eq!(
            api.call("POST", "/api/playbooks/absent/compiles", Some(json!({})))
                .await
                .0,
            422
        );
        assert_eq!(
            api.call(
                "PUT",
                "/api/playbooks/absent/description",
                Some(json!({"markdown":"text"}))
            )
            .await
            .0,
            422
        );
    }

    async fn create(api: &Api, name: &str, scope: Value) -> Value {
        let (status, node) = api
            .call(
                "POST",
                LIBRARY,
                Some(json!({"name": name,"scope": scope,"purpose": "Exercise the scoped library"})),
            )
            .await;
        assert_eq!(status, 200, "{node}");
        assert!(node["active_artifact"].is_null());
        assert_eq!(node["status"], "never_compiled");
        node
    }

    #[tokio::test]
    async fn names_are_unique_in_scope_and_project_lists_include_server_records() {
        let (_db, host, api) = api().await;
        let project = Uuid::new_v4();
        let another = Uuid::new_v4();
        let server = create(&api, "Release", json!({"kind": "server"})).await;
        let local = create(
            &api,
            "Release",
            json!({"kind": "project","project_id": project}),
        )
        .await;
        create(
            &api,
            "Release",
            json!({"kind": "project","project_id": another}),
        )
        .await;
        let body = json!({"name":"Release","scope":{"kind":"server"},"purpose":"Duplicate"});
        assert_eq!(api.call("POST", LIBRARY, Some(body)).await.0, 409);
        let body = json!({"name":"Release","scope":{"kind":"project","project_id":project},"purpose":"Duplicate"});
        assert_eq!(api.call("POST", LIBRARY, Some(body)).await.0, 409);
        assert_eq!(runs(&host.pool).await, 0);
        let (status, list) = api
            .call("GET", &format!("{LIBRARY}?project_id={project}"), None)
            .await;
        assert_eq!(status, 200);
        let ids: BTreeSet<_> = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].clone().to_string())
            .collect();
        assert_eq!(
            ids,
            BTreeSet::from([server["id"].to_string(), local["id"].to_string()])
        );
        let (_, all) = api.call("GET", LIBRARY, None).await;
        assert_eq!(all["items"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn saving_is_separate_from_compiling_and_keeps_the_active_artifact() {
        let (_db, host, api) = api().await;
        let node = create(&api, "Notes", json!({"kind":"server"})).await;
        let id = node["id"].as_str().unwrap();
        let path = format!("{LIBRARY}/{id}");
        let body = json!({"markdown":"Saved text.","expected_revision":1});
        let (status, saved) = api
            .call("PUT", &format!("{path}/description"), Some(body.clone()))
            .await;
        assert_eq!((status, saved["revision"].clone()), (200, json!(2)));
        assert_eq!(runs(&host.pool).await, 0);
        assert_eq!(api.call("GET", &path, None).await.1["status"], "edited");
        assert_eq!(
            api.call("PUT", &format!("{path}/description"), Some(body))
                .await
                .0,
            409
        );
        let (status, compile) = api
            .call(
                "POST",
                &format!("{path}/compiles"),
                Some(json!({"expected_revision":2})),
            )
            .await;
        assert_eq!(status, 200, "{compile}");
        let cid = compile["compile_id"]
            .as_str()
            .unwrap()
            .parse::<i64>()
            .unwrap();
        assert_eq!(runs(&host.pool).await, 1);
        let digest: String =
            sqlx::query_scalar("SELECT source_digest FROM playbook_authoring_runs WHERE id=$1")
                .bind(cid)
                .fetch_one(&host.pool)
                .await
                .unwrap();
        assert_eq!(digest, authoring::source_digest("Saved text."));
        assert_eq!(
            api.call("GET", &format!("{path}/compiles/{cid}/description"), None)
                .await
                .1["markdown"],
            "Saved text."
        );
        // The engine's finished result is independent of the next edit.
        let workspace = authoring::compiler::draft::Workspace {
            markdown: example("source.md").into(),
            record: serde_json::from_str(example("record.json")).unwrap(),
            catalog: authoring::compiler::docs::catalog_registry(),
            facts: serde_json::from_str(example("facts.json")).unwrap(),
            draft: serde_json::from_str(example("draft.json")).unwrap(),
        };
        let artifact =
            serde_json::to_value(authoring::compiler::draft::seal(&workspace).unwrap()).unwrap();
        finish(
            &host.pool,
            cid,
            &Finished {
                status: Ended::Saved,
                activate: true,
                artifact_digest: Some(artifact["digest"].as_str().unwrap().into()),
                artifact: Some(artifact),
                markdown: Some("Saved text.".into()),
                ..Finished::default()
            },
        )
        .await
        .unwrap();
        let (_, history) = api.call("GET", &format!("{path}/compiles"), None).await;
        assert_eq!(history["items"][0]["id"], cid.to_string());
        assert_eq!(history["items"][0]["status"], "saved");
        assert_eq!(history["items"][0]["active"], true);
        assert_eq!(api.call("GET", &format!("{path}/graph"), None).await.0, 200);
        // The callable catalog includes the active playbook itself: there is
        // no separate policy controlling which playbook may call which.
        let catalog = authoring::get(&host.pool, id).await.unwrap().unwrap();
        assert!(catalog.callees.iter().any(|binding| binding == id));
        let before = api.call("GET", &path, None).await.1;
        assert_eq!(before["status"], "compiled");
        let (status, again) = api
            .call(
                "POST",
                &format!("{path}/compiles"),
                Some(json!({"expected_revision":2})),
            )
            .await;
        assert_eq!(status, 200, "{again}");
        assert_ne!(again["compile_id"], compile["compile_id"]);
        assert_eq!(runs(&host.pool).await, 2);
        assert_eq!(
            api.call(
                "PUT",
                &format!("{path}/description"),
                Some(json!({"markdown":"Revised text.","expected_revision":2}))
            )
            .await
            .0,
            200
        );
        let after = api.call("GET", &path, None).await.1;
        assert_eq!(after["status"], "edited");
        assert_eq!(after["active_artifact"], before["active_artifact"]);
        assert_eq!(runs(&host.pool).await, 2);
        assert_eq!(
            api.call(
                "POST",
                &format!("{path}/compiles"),
                Some(json!({"expected_revision":2}))
            )
            .await
            .0,
            409
        );
    }

    #[tokio::test]
    async fn saving_during_a_compile_does_not_compile_the_new_text_on_a_late_result() {
        let (_db, host, api) = api().await;
        let node = create(&api, "In flight", json!({"kind":"server"})).await;
        let id = node["id"].as_str().unwrap();
        let path = format!("{LIBRARY}/{id}");
        assert_eq!(
            api.call(
                "POST",
                &format!("{path}/compiles"),
                Some(json!({"expected_revision":1}))
            )
            .await
            .0,
            200
        );
        let task = latest_task(&host).await;
        assert_eq!(
            api.call(
                "PUT",
                &format!("{path}/description"),
                Some(json!({"markdown":"The new saved description.","expected_revision":1}))
            )
            .await
            .0,
            200
        );
        authoring::completed(&host, task, &answered(saved_outcome()))
            .await
            .unwrap();
        assert_eq!(runs(&host.pool).await, 1);
        let (_, view) = api.call("GET", &path, None).await;
        assert_eq!(view["status"], "edited");
        assert!(view["active_artifact"].is_null());
    }

    #[tokio::test]
    async fn deletion_lists_every_setting_including_the_default() {
        let (_db, host, api) = api().await;
        let node = create(&api, "Assigned", json!({"kind":"server"})).await;
        let id = node["id"].as_str().unwrap();
        let projects = [Uuid::new_v4(), Uuid::new_v4()];
        for (key, value) in [
            ("global.playbooks.delivery".into(), id.to_owned()),
            (
                format!("project.{}.playbooks.delivery", projects[0]),
                id.to_owned(),
            ),
            (
                format!("project.{}.playbooks.routing", projects[1]),
                id.to_owned(),
            ),
            (
                format!("project.{}.playbooks.routing", projects[0]),
                String::new(),
            ),
        ] {
            sqlx::query("INSERT INTO scoped_playbook_settings(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET value=EXCLUDED.value")
                .bind(key).bind(json!(value)).execute(&host.pool).await.unwrap();
        }
        let path = format!("{LIBRARY}/{id}?expected_revision=1");
        let (status, body) = api.call("DELETE", &path, None).await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["code"], "playbook_assigned");
        let places = body["assigned"].as_array().unwrap();
        assert_eq!(places.len(), 3);
        assert!(places.contains(&json!({"project_id":null,"role":"delivery"})));
        assert!(places.contains(&json!({"project_id":projects[0],"role":"delivery"})));
        assert!(places.contains(&json!({"project_id":projects[1],"role":"routing"})));
        sqlx::query("DELETE FROM scoped_playbook_settings WHERE value=$1")
            .bind(json!(id))
            .execute(&host.pool)
            .await
            .unwrap();
        assert_eq!(api.call("DELETE", &path, None).await.0, 204);
        assert_eq!(
            api.call("GET", &format!("{LIBRARY}/{id}"), None).await.0,
            404
        );
    }

    #[tokio::test]
    async fn builtin_documents_are_copied_and_records_are_not_rebuilt() {
        let (_db, host, api) = api().await;
        sqlx::query("UPDATE role_settings SET routing_markdown='Original policy' WHERE singleton")
            .execute(&host.pool)
            .await
            .unwrap();
        ensure_builtin(&host.pool, &routing()).await.unwrap();
        assert_eq!(
            api.call("GET", "/api/playbooks/routing/description", None)
                .await
                .1["markdown"],
            "Original policy"
        );
        assert_eq!(
            api.call(
                "PUT",
                "/api/playbooks/routing/description",
                Some(json!({"markdown":"Saved library policy","expected_revision":1}))
            )
            .await
            .0,
            200
        );
        ensure_builtin(&host.pool, &routing()).await.unwrap();
        assert_eq!(
            api.call("GET", "/api/playbooks/routing/description", None)
                .await
                .1["markdown"],
            "Saved library policy"
        );
        let settings: String =
            sqlx::query_scalar("SELECT routing_markdown FROM role_settings WHERE singleton")
                .fetch_one(&host.pool)
                .await
                .unwrap();
        assert_eq!(settings, "Original policy");
        assert_eq!(runs(&host.pool).await, 0);
        let (status, refusal) = api
            .call("DELETE", "/api/playbooks/routing?expected_revision=2", None)
            .await;
        assert_eq!(status, 409);
        assert_eq!(
            refusal["assigned"],
            json!([{"project_id":null,"role":"routing"}])
        );
    }

    #[tokio::test]
    async fn overriding_a_default_releases_the_builtin_and_protects_its_replacement() {
        let (_db, host, api) = api().await;
        ensure_builtin(&host.pool, &routing()).await.unwrap();
        let replacement = create(&api, "Replacement", json!({"kind":"server"})).await;
        let id = replacement["id"].as_str().unwrap();
        sqlx::query(
            "INSERT INTO scoped_playbook_settings(key,value) VALUES('global.playbooks.routing',$1)",
        )
        .bind(json!(id))
        .execute(&host.pool)
        .await
        .unwrap();
        let (status, body) = api
            .call(
                "DELETE",
                &format!("{LIBRARY}/{id}?expected_revision=1"),
                None,
            )
            .await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["code"], "playbook_assigned");
        assert_eq!(
            body["assigned"],
            json!([{"project_id":null,"role":"routing"}])
        );
        assert_eq!(
            api.call("DELETE", "/api/playbooks/routing?expected_revision=1", None)
                .await
                .0,
            204
        );
    }

    #[tokio::test]
    async fn children_are_listed_in_the_parent_scope_and_have_no_document_or_compiles() {
        let (_db, host, api) = api().await;
        let project = Uuid::new_v4();
        let node = create(
            &api,
            "Parent",
            json!({"kind":"project","project_id":project}),
        )
        .await;
        let id = node["id"].as_str().unwrap();
        // The same persisted shape the existing family publisher writes.
        sqlx::query("INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,commands,events,capabilities,facts,revision,updated_at_ms,parent_source_id,child_name,project_id,name) SELECT 'child','registered','child',scope,purpose,judgment_purpose,commands,events,capabilities,facts,1,updated_at_ms,id,'child',project_id,'Parent.child' FROM playbook_sources WHERE id=$1")
            .bind(id).execute(&host.pool).await.unwrap();
        let (_, list) = api
            .call("GET", &format!("{LIBRARY}?project_id={project}"), None)
            .await;
        let child = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["id"] == "child")
            .unwrap();
        assert_eq!(child["parent_id"], id);
        assert_eq!(child["scope"], node["scope"]);
        assert_eq!(child["status"], "never_compiled");
        for suffix in ["description", "compiles"] {
            assert_eq!(
                api.call("GET", &format!("{LIBRARY}/child/{suffix}"), None)
                    .await
                    .0,
                409
            );
        }
    }
}

#[cfg(feature = "scoped_playbooks")]
mod reads;

#[tokio::test(start_paused = true)]
async fn only_scoped_switch_deadlines_warn_against_blind_retries() {
    use aq_server::admission::{Admission, gate};
    use axum::{Router, body::Body, http::Request, middleware::from_fn_with_state};
    use tower::ServiceExt;
    let app = Router::new()
        .fallback(std::future::pending::<()>)
        .layer(from_fn_with_state(
            Arc::new(Admission::new(&Default::default())),
            gate,
        ));
    for (path, switch, seconds) in [
        ("/api/playbooks/sources/routing/restore", true, 15),
        ("/api/playbooks/sources/routing/rollback", true, 15),
        (
            "/api/playbooks/library/routing/compiles/71/restore",
            true,
            15,
        ),
        (
            "/v1/supervisor/owner/api/playbooks/routing/compiles/71/restore",
            true,
            20,
        ),
        (
            "/v1/supervisor/admin/api/playbooks/library/routing/compiles/71/restore",
            true,
            15,
        ),
        ("/api/v1/commands/playbook.source.rollback", true, 20),
        ("/api/v1/commands/playbook.library.restore", true, 20),
        ("/api/playbooks/sources/routing/runs", false, 15),
        ("/api/playbooks/bindings/routing/rollback", false, 15),
    ] {
        let start = tokio::time::Instant::now();
        let response = app
            .clone()
            .oneshot(Request::post(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 503);
        assert_eq!(start.elapsed().as_secs(), seconds);
        let uncertain = cfg!(feature = "scoped_playbooks") && switch;
        assert_eq!(response.headers().contains_key("retry-after"), !uncertain);
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let error: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("Check the active run"),
            uncertain,
            "{path}"
        );
    }
}
