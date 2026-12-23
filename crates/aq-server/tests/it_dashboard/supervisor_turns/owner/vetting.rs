//! Integrated evidence for approval task 76daee1a. All authority is fixture-local.
use super::*;

#[tokio::test]
async fn both_scopes_replay_owner_actions_with_supervisor_audit_attribution() {
    for scoped in [false, true] {
        let o = build(scoped).await;
        let (_, action) = o.draft();
        let operation: Uuid = serde_json::from_value(action["operation_id"].clone()).unwrap();
        let request = json!({"operation_id":operation,"subject":action["subject"],
            "expected_versions":action["expected_versions"],"params":action["payload"]});
        let (status, first) = o.command("task.activate", request.clone()).await;
        assert_eq!(status, StatusCode::OK, "scoped={scoped}: {first}");
        assert_eq!(first["data"]["disposition"], "confirmed");
        let (status, replay) = o.command("task.activate", request).await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay["data"], first["data"]);
        assert_eq!(o.graph.posts.lock().unwrap().len(), 1, "one Graph effect");

        let principal: (Uuid, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
            "SELECT principal_id,owner_id,supervisor_session_id FROM dashboard_operations WHERE operation_id=$1",
        )
        .bind(operation)
        .fetch_one(&o.f.pool)
        .await
        .unwrap();
        assert_eq!(principal, (o.f.user.id, Some(o.f.user.id), None));
        let audit: Vec<(String, Uuid, String, Option<String>)> = sqlx::query_as(
            "SELECT caller_kind,caller_id,decision,reason_code FROM command_audit WHERE operation_id=$1 AND command='task.activate'",
        )
        .bind(operation)
        .fetch_all(&o.f.pool)
        .await
        .unwrap();
        assert_eq!(audit.len(), 2, "one admission audit per invocation");
        for row in audit {
            assert_eq!(row, ("supervisor".into(), o.f.actor, "allow".into(), None));
        }
    }
}

#[tokio::test]
async fn refused_project_action_retains_admission_audit_without_owner_effect() {
    let o = project_owner().await;
    let (_, mut action) = o.draft();
    let operation: Uuid = serde_json::from_value(action["operation_id"].clone()).unwrap();
    action["payload"]["project_id"] = json!(o.other);
    let request = json!({"operation_id":operation,"subject":action["subject"],
        "expected_versions":action["expected_versions"],"params":action["payload"]});
    let (status, out) = o.command("task.activate", request).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(out["message"], REFUSAL);
    assert!(o.graph.posts.lock().unwrap().is_empty());
    let journaled: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dashboard_operations WHERE operation_id=$1")
            .bind(operation)
            .fetch_one(&o.f.pool)
            .await
            .unwrap();
    assert_eq!(journaled, 0);
    // This row describes command admission, before the bridge's project check.
    // It is not an execution receipt or an audit of the downstream refusal.
    let audit: (String, Uuid, String, Option<String>) = sqlx::query_as(
        "SELECT caller_kind,caller_id,decision,reason_code FROM command_audit WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&o.f.pool)
    .await
    .unwrap();
    assert_eq!(
        audit,
        ("supervisor".into(), o.f.actor, "allow".into(), None)
    );
}

#[tokio::test]
async fn both_scopes_lose_bridge_access_when_control_or_approver_is_invalid() {
    for scoped in [false, true] {
        let o = build(scoped).await;
        let path = format!("/api/projects/{}", o.project);
        assert_eq!(o.supervisor("GET", &path, None).await.0, StatusCode::OK);
        sqlx::query("UPDATE supervisor_controls SET enabled=false WHERE conversation_id=$1")
            .bind(o.f.conversation)
            .execute(&o.f.pool)
            .await
            .unwrap();
        assert_eq!(
            o.supervisor("GET", &path, None).await.0,
            StatusCode::UNAUTHORIZED
        );
        sqlx::query("UPDATE supervisor_controls SET enabled=true WHERE conversation_id=$1")
            .bind(o.f.conversation)
            .execute(&o.f.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE users SET role='viewer' WHERE id=$1")
            .bind(o.f.user.id)
            .execute(&o.f.pool)
            .await
            .unwrap();
        assert_eq!(
            o.supervisor("GET", &path, None).await.0,
            StatusCode::FORBIDDEN
        );
    }
}
