//! Exact source approvals preserve publication policy and are replayable.
use super::{branch::Project, projects::OWNER, *};

/// The generations of the project's repository binding recorded as changing
/// only allowed_refs (task d4894acd).
async fn refs_only_generations(p: &Project) -> Vec<i64> {
    let repository: Uuid = p.record().await["binding"]["repository_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    sqlx::query_scalar("SELECT generation FROM repository_binding_ref_changes WHERE repository_id=$1 AND project_id=$2 ORDER BY generation")
        .bind(repository).bind(p.id).fetch_all(&p.o.env.pool).await.unwrap()
}
fn body(revision: u64, branch: &str) -> Value {
    json!({"operation_id":Uuid::new_v4(),"expected_revision":revision,"branch":branch})
}
async fn approve(p: &Project, body: &Value) -> (StatusCode, Value) {
    p.post("binding/refs/add", body, OWNER).await
}
async fn shown(p: &Project) -> Value {
    let (status, binding) = call(
        &p.o.app,
        &format!("/api/projects/{}/binding/refs", p.id),
        None,
        OWNER,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{binding}");
    binding
}
#[tokio::test]
async fn approvals_are_authoritative_audited_revisioned_and_replayable() {
    let p = Project::registered().await;
    let original = shown(&p).await;
    let request = body(1, "release/v1.4.0");
    let delegated = aq_supervisor_control::read::DelegatedSupervisor {
        actor_id: Uuid::new_v4(),
        project_id: None,
    };
    let changed = aq_supervisor_control::read::DELEGATED_SUPERVISOR
        .scope(delegated, approve(&p, &request))
        .await;
    assert_eq!(changed.0, StatusCode::OK, "{}", changed.1);
    assert_eq!(changed.1["disposition"], "changed");
    assert_eq!(changed.1["revision"], 2);
    let binding = shown(&p).await;
    assert_eq!(
        binding["allowed_refs"],
        json!(["refs/heads/trunk", "refs/heads/release/v1.4.0"])
    );
    assert_eq!(binding["allowed_targets"], original["allowed_targets"]);
    assert_eq!(binding["binding_generation"], 2);
    assert_eq!(approve(&p, &request).await, changed);
    assert_eq!(p.o.fake.lock().unwrap().binding_updates.len(), 1);
    let mut reused = request.clone();
    reused["branch"] = json!("another");
    assert_eq!(approve(&p, &reused).await.0, StatusCode::CONFLICT);
    let stale = approve(&p, &body(1, "release/v1.4.0")).await;
    assert_eq!(stale.0, StatusCode::CONFLICT);
    assert_eq!(stale.1["refusal"]["code"], "revision_conflict");
    let same = approve(&p, &body(2, "release/v1.4.0")).await;
    assert_eq!(same.0, StatusCode::OK, "{}", same.1);
    assert_eq!(same.1["disposition"], "unchanged");
    let remove = body(2, "release/v1.4.0");
    let removed = p.post("binding/refs/remove", &remove, OWNER).await;
    assert_eq!(removed.0, StatusCode::OK, "{}", removed.1);
    assert_eq!(p.post("binding/refs/remove", &remove, OWNER).await, removed);
    let binding = shown(&p).await;
    assert_eq!(binding["allowed_refs"], original["allowed_refs"]);
    assert_eq!(binding["allowed_targets"], original["allowed_targets"]);
    let onboarding: Value = sqlx::query_scalar(
        "SELECT state FROM repository_onboardings WHERE project_id=$1 AND step='bound'",
    )
    .bind(p.id)
    .fetch_one(&p.o.env.pool)
    .await
    .unwrap();
    assert_eq!(
        onboarding["binding_generation"],
        binding["binding_generation"]
    );
    // Approvals and removals both bring generation 1 to the current one, for a
    // stored delivery target as well.
    let (current, target): (i64, Value) = sqlx::query_as(
        "SELECT current_binding_generation($1,1),current_binding_json(jsonb_build_object(
             'publication_target',jsonb_build_object('git',jsonb_build_object(
                 'repository_id',$1::uuid,'binding_generation',1))))",
    )
    .bind(serde_json::from_value::<Uuid>(binding["repository_id"].clone()).unwrap())
    .fetch_one(&p.o.env.pool)
    .await
    .unwrap();
    assert_eq!((current, &binding["binding_generation"]), (3, &json!(3)));
    assert_eq!(target["publication_target"]["git"]["binding_generation"], 3);
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM command_audit WHERE command LIKE 'project.binding.refs.%' AND project_id=$1")
        .bind(p.id).fetch_one(&p.o.env.pool).await.unwrap();
    assert_eq!(audited, 3);
    // The approval and the removal each committed one refs-only generation;
    // the unchanged replay committed none.
    assert_eq!(binding["binding_generation"], 3);
    assert_eq!(refs_only_generations(&p).await, [2, 3]);
}
#[tokio::test]
async fn missing_invalid_protected_and_project_supervisor_requests_are_typed_refusals() {
    let p = Project::registered().await;
    for branch in [
        "*",
        "topic/*",
        "refs/heads/topic",
        "aq-try/task",
        "a..b",
        "a b",
        "",
        "x.lock",
        "HEAD",
    ] {
        let refused = approve(&p, &body(1, branch)).await;
        assert_eq!(refused.0, StatusCode::CONFLICT, "{branch}: {}", refused.1);
        assert_eq!(refused.1["refusal"]["code"], "invalid_branch");
    }
    for branch in ["main", "trunk"] {
        let refused = p.post("binding/refs/remove", &body(1, branch), OWNER).await;
        assert_eq!(refused.0, StatusCode::CONFLICT);
        assert_eq!(refused.1["refusal"]["code"], "protected_branch");
    }
    let delegated = aq_supervisor_control::read::DelegatedSupervisor {
        actor_id: Uuid::new_v4(),
        project_id: Some(p.id),
    };
    let request = body(1, "release/v1.4.0");
    let refused = aq_supervisor_control::read::DELEGATED_SUPERVISOR
        .scope(delegated, approve(&p, &request))
        .await;
    assert_eq!(refused.0, StatusCode::FORBIDDEN, "{}", refused.1);
    assert_eq!(
        p.post("binding/refs/add", &request, "viewer@localhost")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let original = shown(&p).await;
    let missing = body(1, "missing");
    let refused = approve(&p, &missing).await;
    assert_eq!(refused.0, StatusCode::CONFLICT, "{}", refused.1);
    assert_eq!(refused.1["refusal"]["code"], "branch_not_found");
    assert_eq!(approve(&p, &missing).await, refused);
    // The approval and its restoration both changed only allowed_refs.
    assert_eq!(refs_only_generations(&p).await, [2, 3]);
    let binding = shown(&p).await;
    assert_eq!(binding["allowed_refs"], original["allowed_refs"]);
    assert_eq!(binding["allowed_targets"], original["allowed_targets"]);
    assert_eq!(
        p.record().await["binding"]["repository_binding_generation"],
        binding["binding_generation"]
    );
}
#[tokio::test]
async fn a_failed_remote_read_resumes_the_original_binding_update() {
    let p = Project::registered().await;
    let request = body(1, "release/v1.4.0");
    p.o.fake.lock().unwrap().fail_sync = true;
    assert_eq!(approve(&p, &request).await.0, StatusCode::CONFLICT);
    assert_eq!(p.o.fake.lock().unwrap().generation, 2);
    assert_eq!(p.record().await["revision"], 1);
    let done = approve(&p, &request).await;
    assert_eq!(done.0, StatusCode::OK, "{}", done.1);
    assert_eq!(p.o.fake.lock().unwrap().binding_updates.len(), 1);
    assert_eq!(done.1["revision"], 2);
}

#[tokio::test]
async fn a_host_registered_home_needs_no_onboarding_record_to_approve_sources() {
    let p = Project::registered().await;
    sqlx::query("DELETE FROM repository_onboardings WHERE project_id=$1")
        .bind(p.id)
        .execute(&p.o.env.pool)
        .await
        .unwrap();
    let changed = approve(&p, &body(1, "release/v1.4.0")).await;
    assert_eq!(changed.0, StatusCode::OK, "{}", changed.1);
    assert_eq!(changed.1["revision"], 2);
    let binding = shown(&p).await;
    assert_eq!(
        binding["allowed_refs"],
        json!(["refs/heads/trunk", "refs/heads/release/v1.4.0"])
    );
    assert_eq!(binding["allowed_targets"], json!(["refs/heads/trunk"]));
    assert_eq!(
        p.record().await["binding"]["repository_binding_generation"],
        binding["binding_generation"]
    );
}
