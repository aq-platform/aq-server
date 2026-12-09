//! `project.delete`: a disabled, quiet project leaves the project lists, its
//! supervisor stops, and its revisions and receipts stay readable by id. Until
//! then each call names what blocks it.
use super::*;
use crate::common::sealed;

const P: Uuid = Uuid::from_u128(1);

async fn post(env: &Env, suffix: &str, body: Value) -> (StatusCode, Value) {
    call(
        &env.app,
        &format!("{}/{suffix}", path()),
        Some(body),
        "owner@localhost",
    )
    .await
}
async fn get(env: &Env, uri: &str) -> (StatusCode, Value) {
    call(&env.app, uri, None, "owner@localhost").await
}
fn delete_body(revision: u64, reason: &str) -> Value {
    json!({"operation_id":Uuid::new_v4(),"expected_revision":revision,"reason":reason})
}
/// The blocker codes of a refusal, in order, and the ids each names.
fn blockers(refused: &(StatusCode, Value)) -> Vec<(String, Vec<String>)> {
    assert_eq!(refused.0, StatusCode::CONFLICT, "{}", refused.1);
    assert_eq!(
        refused.1["error"], "project_delete_blocked",
        "{}",
        refused.1
    );
    assert_eq!(refused.1["project_id"], json!(P));
    refused.1["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            let ids: Vec<String> = b["ids"]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| id.as_str().unwrap().to_owned())
                .collect();
            // `project_enabled` names no id; every other blocker its ids.
            assert_eq!(b["count"], json!(ids.len().max(1)), "{b}");
            (b["code"].as_str().unwrap().to_owned(), ids)
        })
        .collect()
}
async fn owner_id(env: &Env) -> Uuid {
    sqlx::query_scalar("SELECT id FROM users WHERE email='owner@localhost'")
        .fetch_one(&env.pool)
        .await
        .unwrap()
}

/// What keeps the fixture project from being deleted: an attempt still
/// running, an attempt that stopped but holds its task with a result no
/// delivery decided yet, and an owner task create whose outcome is pending.
struct Quiet {
    live: Uuid,
    held: Uuid,
    result: Uuid,
    operation: Uuid,
}
impl Quiet {
    async fn seed(env: &Env) -> Self {
        let owner = owner_id(env).await;
        let (live, held, result, operation) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let mut tx = sealed::replica(&env.pool).await;
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,gen_random_uuid(),$2,gen_random_uuid(),gen_random_uuid(),TRUE,jsonb_build_object('offer',jsonb_build_object('spec',jsonb_build_object('project_id',$3::text))))")
            .bind(live).bind(env.node).bind(P).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,kind,state) VALUES($1,gen_random_uuid(),$2,gen_random_uuid(),gen_random_uuid(),TRUE,'profiled_v1',jsonb_build_object('schema_version','1','status','stopped','offer',jsonb_build_object('manifest',jsonb_build_object('bindings',jsonb_build_object('project_id',$3::text)))))")
            .bind(held).bind(env.node).bind(P).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO profiled_authority_hot(attempt_id,state,record_revision,authority_revision,grant_revision) VALUES($1,'{\"stop\":{\"kind\":\"stopped\"}}',1,1,0)")
            .bind(held).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO profiled_result_heads(attempt_id,report_id) VALUES($1,$2)")
            .bind(held)
            .bind(result)
            .execute(&mut *tx)
            .await
            .unwrap();
        // Another project's held attempt blocks nothing here.
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES(gen_random_uuid(),gen_random_uuid(),$1,gen_random_uuid(),gen_random_uuid(),TRUE,jsonb_build_object('offer',jsonb_build_object('spec',jsonb_build_object('project_id',gen_random_uuid()::text))))")
            .bind(env.node).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO human_graph_operations(operation_id,actor_id,project_id,project_revision,project_binding,workspace_id,task_id,request_bytes,request_digest,payload_bytes,payload_digest,service_identity,status,created_at_ms,expires_at_ms,retained_bytes) VALUES($1,$2,$3,1,'{}',$4,$1,$5,$6,$5,$6,'{}','{\"state\":\"pending\"}',1000000,1001000,1)")
            .bind(operation).bind(owner).bind(P).bind(Uuid::from_u128(3)).bind(b"{}".as_slice()).bind(format!("sha256:{}", "a".repeat(64))).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        Self {
            live,
            held,
            result,
            operation,
        }
    }
    /// The delivery decides the result: the attempt still holds its task.
    async fn decide(&self, env: &Env) {
        sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,decided_at_ms) SELECT $1,task_id,'completed',1 FROM execution_attempts WHERE attempt_id=$2")
            .bind(self.result)
            .bind(self.held)
            .execute(&env.pool)
            .await
            .unwrap();
    }
    /// Both attempts release their tasks and the operation settles.
    async fn settle(&self, env: &Env) {
        let mut tx = sealed::replica(&env.pool).await;
        sqlx::query("UPDATE execution_attempts SET holds_task=FALSE WHERE attempt_id=ANY($1)")
            .bind([self.live, self.held])
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("DELETE FROM human_graph_operations WHERE operation_id=$1")
            .bind(self.operation)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
}

/// The project supervisor's control, enabled as the owner approved it.
async fn enable_supervisor(env: &Env) -> Uuid {
    let owner = owner_id(env).await;
    sqlx::query_scalar("UPDATE supervisor_controls SET enabled=TRUE,revision=revision+1,profile='{}'::jsonb,approved_by=$2 WHERE conversation_id=(SELECT conversation_id FROM project_supervisor_conversations WHERE project_id=$1) RETURNING conversation_id")
        .bind(P)
        .bind(owner)
        .fetch_one(&env.pool)
        .await
        .unwrap()
}

fn names(listed: &Value) -> bool {
    listed.to_string().contains(&P.to_string())
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn global_supervisor_discovers_deletes_and_replays_but_project_supervisor_is_refused() {
    use crate::common::supervisor::{supervised, supervisor_token};
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let env = setup(false).await;
    bind(&env).await;
    let global = supervisor_token(&env.state, &env.pool, None).await;
    let project = supervisor_token(&env.state, &env.pool, Some(P)).await;
    let machine = aq_server::build_worker_router_with_owner_app(env.state.clone(), env.app.clone());
    // aq-supervisor-host's aq_discover forwards to this endpoint with the
    // supervisor credential, rather than using the owner's discovery list.
    let response = machine
        .clone()
        .oneshot(
            Request::get("/api/v1/commands")
                .header("authorization", format!("Bearer {global}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let discovery: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(discovery["principal"], "supervisor");
    let command = discovery["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|command| command["name"] == "project.delete")
        .expect("global supervisor discovers project.delete");
    assert_eq!(command["grant"], "project.admin");

    let params = |revision| {
        let mut body = delete_body(revision, "scratch project retired by global supervisor");
        body["project_id"] = json!(P);
        body
    };
    let enabled = supervised(&machine, &global, "project.delete", params(1)).await;
    assert_eq!(blockers(&enabled), [("project_enabled".into(), vec![])]);
    let disabled = supervised(
        &machine,
        &global,
        "project.disable",
        json!({"project_id":P,"operation_id":Uuid::new_v4(),"expected_revision":1}),
    )
    .await;
    assert_eq!(disabled.0, StatusCode::OK, "{}", disabled.1);

    let quiet = Quiet::seed(&env).await;
    let busy = supervised(&machine, &global, "project.delete", params(2)).await;
    assert_eq!(
        blockers(&busy),
        [
            ("live_attempts".into(), vec![quiet.live.to_string()]),
            ("held_attempts".into(), vec![quiet.held.to_string()]),
            ("pending_deliveries".into(), vec![quiet.held.to_string()]),
            ("open_operations".into(), vec![quiet.operation.to_string()]),
        ]
    );
    quiet.decide(&env).await;
    quiet.settle(&env).await;
    // Even a quiet, disabled project cannot be deleted by a project supervisor.
    for target in [P, Uuid::new_v4()] {
        let mut request = params(2);
        request["project_id"] = json!(target);
        let refused = supervised(&machine, &project, "project.delete", request).await;
        assert_eq!(refused.0, StatusCode::FORBIDDEN, "{}", refused.1);
        assert_eq!(refused.1["error"], "supervisor_refused");
    }
    let stale = supervised(&machine, &global, "project.delete", params(1)).await;
    assert_eq!(stale.0, StatusCode::CONFLICT, "{}", stale.1);
    assert_eq!(stale.1["message"], "project revision changed");

    let request = params(2);
    let deleted = supervised(&machine, &global, "project.delete", request.clone()).await;
    assert_eq!(deleted.0, StatusCode::OK, "{}", deleted.1);
    assert_eq!(deleted.1["disposition"], "deleted");
    let actor: Uuid = sqlx::query_scalar("SELECT c.actor_id FROM supervisor_controls c JOIN supervisor_conversation_ids i USING(conversation_id) WHERE i.project_id IS NULL")
        .fetch_one(&env.pool).await.unwrap();
    let audit = &deleted.1["deleted"];
    assert_eq!(audit["by"], json!(owner_id(&env).await));
    assert_eq!(audit["supervisor_actor_id"], json!(actor));
    assert_eq!(audit["reason"], request["reason"]);
    assert!(audit["at_ms"].is_i64());
    let retained: Value =
        sqlx::query_scalar("SELECT deleted FROM project_execution_bindings WHERE project_id=$1")
            .bind(P)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    assert_eq!(&retained, audit);
    assert_eq!(
        supervised(&machine, &global, "project.delete", request.clone()).await,
        deleted,
        "the global supervisor replays the exact deletion receipt"
    );
    let mut changed = request;
    changed["reason"] = json!("changed reason");
    let reused = supervised(&machine, &global, "project.delete", changed).await;
    assert_eq!(reused.0, StatusCode::CONFLICT, "{}", reused.1);
    assert_eq!(
        reused.1["message"],
        "operation ID reused with changed content"
    );
}

#[tokio::test]
async fn delete_names_its_blockers_until_the_project_is_disabled_and_quiet() {
    let env = setup(false).await;
    bind(&env).await;
    // An enabled project is refused, and nothing else blocks it yet.
    let enabled = post(&env, "delete", delete_body(1, "scratch project")).await;
    assert_eq!(blockers(&enabled), [("project_enabled".into(), vec![])]);
    let disabled = post(
        &env,
        "disable",
        json!({"operation_id":Uuid::new_v4(),"expected_revision":1}),
    )
    .await;
    assert_eq!(disabled.0, StatusCode::OK, "{}", disabled.1);
    assert_eq!(disabled.1["record"]["revision"], 2);

    let quiet = Quiet::seed(&env).await;
    let busy = blockers(&post(&env, "delete", delete_body(2, "scratch project")).await);
    let (live, held, operation) = (
        quiet.live.to_string(),
        quiet.held.to_string(),
        quiet.operation.to_string(),
    );
    assert_eq!(
        busy,
        [
            ("live_attempts".into(), vec![live.clone()]),
            ("held_attempts".into(), vec![held.clone()]),
            ("pending_deliveries".into(), vec![held.clone()]),
            ("open_operations".into(), vec![operation.clone()]),
        ]
    );
    quiet.decide(&env).await;
    let decided = blockers(&post(&env, "delete", delete_body(2, "scratch project")).await);
    assert_eq!(
        decided,
        [
            ("live_attempts".into(), vec![live]),
            ("held_attempts".into(), vec![held]),
            ("open_operations".into(), vec![operation]),
        ]
    );
    // A refusal changed nothing: the project is listed at its revision.
    let listed = get(&env, "/api/projects").await;
    assert!(names(&listed.1), "{}", listed.1);
    assert_eq!(get(&env, &path()).await.1["revision"], 2);
    quiet.settle(&env).await;
    let gone = post(&env, "delete", delete_body(2, "scratch project")).await;
    assert_eq!(gone.0, StatusCode::OK, "{}", gone.1);
    assert_eq!(gone.1["disposition"], "deleted");
}

#[tokio::test]
async fn deleting_a_project_hides_it_stops_its_supervisor_and_keeps_its_history() {
    let env = setup(false).await;
    bind(&env).await;
    let disabled = post(
        &env,
        "disable",
        json!({"operation_id":Uuid::new_v4(),"expected_revision":1}),
    )
    .await;
    assert_eq!(disabled.0, StatusCode::OK, "{}", disabled.1);
    let supervisor = enable_supervisor(&env).await;
    let reads = [
        "/api/projects",
        "/api/v1/projects",
        "/api/human/overview/tasks",
    ];
    for uri in reads {
        let (status, listed) = get(&env, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {listed}");
        assert!(names(&listed), "{uri} lists the project before: {listed}");
    }

    // A stale revision and an empty reason are refused; nothing changes.
    let stale = post(&env, "delete", delete_body(1, "scratch project")).await;
    assert_eq!(stale.0, StatusCode::CONFLICT, "{}", stale.1);
    assert_eq!(stale.1["message"], "project revision changed");
    for reason in ["", "   "] {
        let empty = post(&env, "delete", delete_body(2, reason)).await;
        assert_eq!(empty.0, StatusCode::BAD_REQUEST, "{}", empty.1);
    }
    let unnamed = post(
        &env,
        "delete",
        json!({"operation_id":Uuid::new_v4(),"expected_revision":2}),
    )
    .await;
    assert!(unnamed.0.is_client_error(), "{}", unnamed.1);
    assert_eq!(get(&env, &path()).await.1["revision"], 2);

    let request = delete_body(2, "Local scratch development is retired");
    let deleted = post(&env, "delete", request.clone()).await;
    assert_eq!(deleted.0, StatusCode::OK, "{}", deleted.1);
    let receipt = &deleted.1;
    assert_eq!(receipt["disposition"], "deleted");
    assert_eq!(receipt["project_id"], json!(P));
    assert_eq!(receipt["revision"], 3);
    assert_eq!(receipt["operation_id"], request["operation_id"]);
    assert_eq!(
        receipt["deleted"]["reason"],
        "Local scratch development is retired"
    );
    assert_eq!(receipt["deleted"]["by"], json!(owner_id(&env).await));
    assert!(receipt["deleted"]["at_ms"].is_i64());
    assert!(receipt["deleted"]["supervisor_actor_id"].is_null());
    assert_eq!(receipt["supervisors_stopped"], json!([supervisor]));

    // A retry with the same operation replays the outcome; changed content
    // under it, or a new deletion, is refused.
    let replay = post(&env, "delete", request.clone()).await;
    assert_eq!(replay, deleted);
    let mut changed = request.clone();
    changed["reason"] = "another reason".into();
    let changed = post(&env, "delete", changed).await;
    assert_eq!(changed.0, StatusCode::CONFLICT, "{}", changed.1);
    let again = post(&env, "delete", delete_body(3, "again")).await;
    assert_eq!(again.0, StatusCode::CONFLICT, "{}", again.1);
    assert_eq!(again.1["message"], "project_deleted");

    // Gone from the lists, the dashboard and task.overview.
    for uri in reads {
        let (status, listed) = get(&env, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {listed}");
        assert!(!names(&listed), "{uri} still lists the project: {listed}");
    }
    let scoped = get(&env, &format!("/api/human/overview/tasks?project_id={P}")).await;
    assert_eq!(scoped.0, StatusCode::NOT_FOUND, "{}", scoped.1);
    // Its supervisor is stopped and stays stopped.
    let (enabled, revision): (bool, i64) =
        sqlx::query_as("SELECT enabled,revision FROM supervisor_controls WHERE conversation_id=$1")
            .bind(supervisor)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    assert!(!enabled);
    let restart = call(
        &env.app,
        &format!("/api/supervisors/{supervisor}/control"),
        Some(json!({"operation_id":Uuid::new_v4(),"expected_revision":revision,"enabled":true})),
        "owner@localhost",
    )
    .await;
    assert_eq!(restart.0, StatusCode::CONFLICT, "{}", restart.1);

    // Its record, every revision and the tombstone stay readable by id.
    let (status, record) = get(&env, &path()).await;
    assert_eq!(status, StatusCode::OK, "{record}");
    assert_eq!(record["revision"], 3);
    assert_eq!(record["binding"]["project_id"], json!(P));
    for revision in 1..=3 {
        let (status, old) = get(&env, &format!("{}/revisions/{revision}", path())).await;
        assert_eq!(status, StatusCode::OK, "{old}");
        assert_eq!(old["revision"], revision);
    }
    let tombstone: Value =
        sqlx::query_scalar("SELECT deleted FROM project_execution_bindings WHERE project_id=$1")
            .bind(P)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    assert_eq!(tombstone, receipt["deleted"]);
    // And no later binding change brings it back.
    let refused = [
        post(
            &env,
            "disable",
            json!({"operation_id":Uuid::new_v4(),"expected_revision":3}),
        )
        .await,
        post(
            &env,
            "pause",
            json!({"operation_id":Uuid::new_v4(),"reason":"x"}),
        )
        .await,
        call(
            &env.app,
            &path(),
            Some(json!({"operation_id":Uuid::new_v4(),"expected_revision":3,"binding":env.body})),
            "owner@localhost",
        )
        .await,
    ];
    for (status, body) in refused {
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["message"], "project_deleted", "{body}");
    }
}
