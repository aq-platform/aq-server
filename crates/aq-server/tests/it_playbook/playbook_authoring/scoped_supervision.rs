//! Scope, escalation and provenance for spec 0023 §6.
use super::*;

const LIBRARY: &str = "/api/playbooks/library";

pub(super) fn delegated(owner: &Api, project_id: Option<Uuid>) -> Api {
    Api(owner.0.clone().layer(axum::Extension(
        aq_supervisor_control::read::DelegatedSupervisor {
            actor_id: Uuid::new_v4(),
            project_id,
        },
    )))
}

async fn create(api: &Api, scope: Value) -> String {
    let (status, body) = api
        .call(
            "POST",
            LIBRARY,
            Some(json!({"name":"Automatic checks","scope":scope,"purpose":"Test a change"})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let id = body["id"].as_str().unwrap();
    let (status, body) = api
        .call(
            "PUT",
            &format!("{LIBRARY}/{id}/description"),
            Some(json!({"expected_revision":1,"markdown":"Check a change."})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    id.to_owned()
}

async fn compile(api: &Api, id: &str) -> i64 {
    let (status, body) = api
        .call(
            "POST",
            &format!("{LIBRARY}/{id}/compiles"),
            Some(json!({"expected_revision":2})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    body["compile_id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn every_library_handler_checks_the_stored_scope_on_both_aliases() {
    let (_db, _host, owner) = api().await;
    let project = Uuid::new_v4();
    let local = delegated(&owner, Some(project));
    let other = delegated(&owner, Some(Uuid::new_v4()));
    let global = delegated(&owner, None);
    let id = create(&local, json!({"kind":"project","project_id":project})).await;
    for (method, suffix) in [
        ("POST", ""),
        ("PUT", "/id/markdown"),
        ("POST", "/id/runs"),
        ("POST", "/id/rollback"),
        ("POST", "/id/restore"),
        ("DELETE", "/id"),
        ("POST", "/routing/recompile"),
    ] {
        assert_eq!(
            global
                .call(method, &format!("{SOURCES}{suffix}"), None)
                .await
                .0,
            403,
            "{method} {suffix}"
        );
    }
    let server = create(&global, json!({"kind":"server"})).await;
    for (actor, forbidden) in [(&local, &server), (&global, &id), (&other, &id)] {
        for prefix in [LIBRARY, "/api/playbooks"] {
            for (method, suffix) in [
                ("GET", ""),
                ("GET", "/description"),
                ("PUT", "/description"),
                ("GET", "/compiles"),
                ("POST", "/compiles"),
                ("GET", "/compiles/1/description"),
                ("GET", "/graph?compile=1"),
                ("POST", "/compiles/1/answer"),
                ("POST", "/compiles/1/restore"),
                ("DELETE", "?expected_revision=2"),
            ] {
                let path = format!("{prefix}/{forbidden}{suffix}");
                assert_eq!(
                    actor.call(method, &path, None).await.0,
                    403,
                    "{method} {path}"
                );
            }
        }
    }
    for (actor, allowed) in [(&global, &server), (&local, &id)] {
        let (status, list) = actor.call("GET", LIBRARY, None).await;
        assert_eq!(status, 200);
        assert_eq!(list["items"].as_array().unwrap().len(), 1);
        assert_eq!(list["items"][0]["id"], allowed.as_str());
        assert_eq!(
            actor
                .call(
                    "DELETE",
                    &format!("{LIBRARY}/{allowed}?expected_revision=2"),
                    None
                )
                .await
                .0,
            204
        );
    }
}

#[tokio::test]
async fn attempts_are_per_playbook_replays_preserve_the_actor_and_only_a_save_resets_the_limit() {
    let (_db, host, owner) = api().await;
    let project = Uuid::new_v4();
    let local = delegated(&owner, Some(project));
    let id = create(&local, json!({"kind":"project","project_id":project})).await;
    let path = format!("{LIBRARY}/{id}/compiles");
    for _ in 0..3 {
        let run = compile(&local, &id).await;
        assert_eq!(run, compile(&owner, &id).await);
        let (_, history) = owner.call("GET", &path, None).await;
        assert_eq!(history["items"][0]["by"]["kind"], "supervisor");
        assert_eq!(history["items"][0]["edited_by"], history["items"][0]["by"]);
        finish(
            &host.pool,
            run,
            &Finished {
                status: Ended::Question,
                question: Some(json!({"question":"Which branch?"})),
                ..Finished::default()
            },
        )
        .await
        .unwrap();
        sqlx::query("UPDATE playbook_authoring_runs SET differences=$2 WHERE id=$1")
            .bind(run)
            .bind(json!([{"case":"release","field":"input.branch"}]))
            .execute(&host.pool)
            .await
            .unwrap();
    }
    // Exhaustion escalates even when there is no fourth attempt.
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM internal_tasks WHERE affected_kind='playbook_fix' AND affected_id=$1 AND project_id IS NULL AND escalate")
        .bind(&id).fetch_one(&host.pool).await.unwrap();
    assert_eq!(count, 1);
    for _ in 0..2 {
        assert_eq!(
            local
                .call("POST", &path, Some(json!({"expected_revision":2})))
                .await
                .0,
            409
        );
        authoring::tick(&host).await.unwrap();
    }
    let messages: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT project_id,body FROM test_compile_notices")
            .fetch_all(&host.pool)
            .await
            .unwrap();
    assert_eq!(messages.len(), 3);
    for (recipient, body) in messages {
        assert_eq!(recipient, project);
        for value in [id.as_str(), "needs_answer", "Which branch?", "input.branch"] {
            assert!(body.contains(value), "{body}");
        }
    }
    let saved = compile(&owner, &id).await;
    finish(
        &host.pool,
        saved,
        &Finished {
            status: Ended::Saved,
            artifact_digest: Some("example".into()),
            artifact: Some(json!({})),
            ..Finished::default()
        },
    )
    .await
    .unwrap();
    let disposition:String=sqlx::query_scalar("SELECT escalation FROM internal_tasks WHERE affected_kind='playbook_fix' AND affected_id=$1").bind(&id).fetch_one(&host.pool).await.unwrap();
    assert_eq!(disposition, "resolved");
    assert_ne!(compile(&local, &id).await, saved);
    let (_, history) = local.call("GET", &path, None).await;
    assert_eq!(history["items"][1]["by"]["kind"], "owner");
    assert_eq!(history["items"][1]["edited_by"]["kind"], "supervisor");
}

#[tokio::test]
async fn configured_cap_escalates_server_playbooks_to_the_owner_and_zero_stops_new_starts() {
    let (_db, host, owner) = api().await;
    let global = delegated(&owner, None);
    let id = create(&global, json!({"kind":"server"})).await;
    sqlx::query("INSERT INTO scoped_playbook_settings(key,value) VALUES('global.playbooks.supervisor_fix_attempts','1') ON CONFLICT(key) DO UPDATE SET value=EXCLUDED.value")
        .execute(&host.pool).await.unwrap();
    let run = compile(&global, &id).await;
    finish(
        &host.pool,
        run,
        &Finished {
            status: Ended::Refused,
            refusal: Some("Invalid output".into()),
            ..Finished::default()
        },
    )
    .await
    .unwrap();
    authoring::tick(&host).await.unwrap();
    let message: String =
        sqlx::query_scalar("SELECT body FROM test_compile_notices WHERE project_id IS NULL")
            .fetch_one(&host.pool)
            .await
            .unwrap();
    assert!(message.contains("Invalid output"));
    let escalation:String=sqlx::query_scalar("SELECT escalation FROM internal_tasks WHERE affected_kind='playbook_fix' AND affected_id=$1")
        .bind(&id).fetch_one(&host.pool).await.unwrap();
    assert_eq!(escalation, "owner");
    sqlx::query("UPDATE scoped_playbook_settings SET value='0' WHERE key='global.playbooks.supervisor_fix_attempts'").execute(&host.pool).await.unwrap();
    let project = Uuid::new_v4();
    let local = delegated(&owner, Some(project));
    let other = create(&local, json!({"kind":"project","project_id":project})).await;
    assert_eq!(
        local
            .call(
                "POST",
                &format!("{LIBRARY}/{other}/compiles"),
                Some(json!({"expected_revision":2}))
            )
            .await
            .0,
        409
    );
    assert_eq!(runs(&host.pool).await, 1);
}

#[tokio::test]
async fn owner_source_commands_preserve_the_editor_and_initiator_across_operation_replay() {
    let (_db, host, owner) = api().await;
    let (status, created) = owner
        .call("POST", SOURCES, Some(registration(example("source.md"))))
        .await;
    assert_eq!(status, 200, "{created}");
    let path = format!("{LIBRARY}/{NOTIFY}");
    let edit = json!({"markdown":"Description from the library","expected_revision":1});
    assert_eq!(
        owner
            .call("PUT", &format!("{path}/description"), Some(edit))
            .await
            .0,
        200
    );
    let command =
        json!({"markdown":reworded(2),"expected_revision":2,"operation_id":Uuid::new_v4()});
    for _ in 0..2 {
        let (status, result) = owner
            .call(
                "PUT",
                &format!("{SOURCES}/{NOTIFY}/markdown"),
                Some(command.clone()),
            )
            .await;
        assert_eq!(status, 200, "{result}");
        assert_eq!(result["revision"], 3);
    }
    let (_, description) = owner
        .call("GET", &format!("{path}/description"), None)
        .await;
    assert_eq!(description["markdown"], reworded(2));
    let (_, compiles) = owner.call("GET", &format!("{path}/compiles"), None).await;
    assert_eq!(runs(&host.pool).await, 2);
    for compile in compiles["items"].as_array().unwrap() {
        assert_eq!(compile["by"]["kind"], "owner");
        assert_eq!(compile["edited_by"], compile["by"]);
    }
}
