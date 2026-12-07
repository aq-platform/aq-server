//! Questions are scoped by the asking task's retained project, including when
//! two projects share the same Graph workspace.
use super::*;

async fn question(o: &Owner, project: Uuid) -> Uuid {
    let (id, attempt, node, task) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at) VALUES($1,'question-worker',$2,'test',1,now())")
        .bind(node).bind(Uuid::new_v4().to_string()).execute(&o.f.pool).await.unwrap();
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,TRUE,'{}')")
        .bind(attempt).bind(task).bind(node).bind(Uuid::new_v4()).bind(Uuid::new_v4()).execute(&o.f.pool).await.unwrap();
    sqlx::query("INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,project_id,workspace_id,task_id,session,attempt_generation,question,question_digest,subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,'{}',1,'May I proceed?','test','1',1,'pending',2000000,$8,1000000)")
        .bind(id).bind(attempt).bind(Uuid::new_v4()).bind(node).bind(project).bind(o.workspace).bind(task).bind(Uuid::new_v4()).execute(&o.f.pool).await.unwrap();
    id
}

fn answer(id: Uuid) -> Value {
    json!({"operation_id":Uuid::new_v4(),"params":{"decision_id":id,"expected_revision":"1","answer":"Proceed"}})
}

#[tokio::test]
async fn project_supervisor_lists_shows_and_answers_only_own_questions() {
    let o = project_owner().await;
    let own = question(&o, o.project).await;
    let foreign = question(&o, o.other).await;
    // Relational questions remain scoped even with a shared Graph workspace.
    sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{graph_workspace_id}',to_jsonb($2::text)) WHERE project_id=$1")
        .bind(o.other).bind(o.workspace.to_string()).execute(&o.f.pool).await.unwrap();
    let (status, list) = o.command("question.list", json!({"params":{}})).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list["items"][0]["decision_id"], json!(own));
    let (status, show) = o
        .command("question.show", json!({"params":{"decision_id":own}}))
        .await;
    assert_eq!(status, StatusCode::OK, "{show}");
    assert_eq!(show["item"]["decision_id"], json!(own));
    for (name, request, reason) in [
        (
            "question.list",
            json!({"params":{"project_id":o.other}}),
            "Question list must stay within the supervisor's project",
        ),
        (
            "question.show",
            json!({"params":{"decision_id":foreign}}),
            "Question belongs to another project",
        ),
        (
            "question.answer",
            answer(foreign),
            "Question belongs to another project",
        ),
    ] {
        let (status, out) = o.command(name, request).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {out}");
        assert_eq!(out["message"], reason, "{out}");
    }
    let (status, out) = o.command("question.answer", answer(own)).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["disposition"], "confirmed", "{out}");
    let (status, closed) = o
        .command("question.list", json!({"params":{"state":"closed"}}))
        .await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["items"][0]["answer"], "Proceed");
    let revision: i64 =
        sqlx::query_scalar("SELECT decision_revision FROM question_decisions WHERE decision_id=$1")
            .bind(foreign)
            .fetch_one(&o.f.pool)
            .await
            .unwrap();
    assert_eq!(revision, 1, "foreign question was not changed");
    let (status, missing) = o
        .command(
            "question.show",
            json!({"params":{"decision_id":Uuid::new_v4()}}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    assert_eq!(missing["message"], "Question decision not found");
}

#[tokio::test]
async fn global_supervisor_and_owner_keep_access_to_questions_across_projects() {
    let o = owner().await;
    let first = question(&o, o.project).await;
    let second = question(&o, o.other).await;
    let (status, list) = o.command("question.list", json!({"params":{}})).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"].as_array().unwrap().len(), 2);
    for id in [first, second] {
        let path = format!("/api/questions/decisions/{id}");
        assert_eq!(
            o.command("question.show", json!({"params":{"decision_id":id}}))
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            call(&o.owner, "GET", &path, As::Owner { csrf: false }, None)
                .await
                .0,
            StatusCode::OK
        );
    }
    let (status, out) = o.command("question.answer", answer(second)).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["disposition"], "confirmed", "{out}");
    let request = answer(first);
    let operation = request["operation_id"].clone();
    let body = json!({"kind":"question.answer","operation_id":operation,"subject":{"type":"decision","id":first,"revision":"1"},"expected_versions":{"decision":"1"},"payload":{"operation_id":operation,"expected_revision":"1","answer":"Proceed"}});
    let (status, out) = call(
        &o.owner,
        "POST",
        "/api/v1/actions",
        As::Owner { csrf: true },
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["disposition"], "confirmed", "{out}");
}

/// The supervisor reaches the same decision as the Decisions and Results
/// pages: it filters by the exact result revision and answers one choice.
#[tokio::test]
async fn project_supervisor_answers_a_choice_question_linked_to_a_result_revision() {
    let o = project_owner().await;
    let linked = question(&o, o.project).await;
    let legacy = question(&o, o.project).await;
    let (result, revision) = (Uuid::new_v4(), "ab".repeat(32));
    let choices = json!([
        {"option_id":"restore_branch","label":"Restore branch"},
        {"option_id":"publish_new_branch","label":"Publish new branch"},
        {"option_id":"drop_change","label":"Drop change"},
    ]);
    sqlx::query("UPDATE question_decisions SET options=$2,result_id=$3,result_revision=$4 WHERE decision_id=$1")
        .bind(linked).bind(&choices).bind(result).bind(&revision).execute(&o.f.pool).await.unwrap();
    let filter = |revision: &str| json!({"params":{"result_id":result,"result_revision":revision}});
    let (status, list) = o.command("question.list", filter(&revision)).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list["items"][0]["decision_id"], json!(linked));
    assert_eq!(list["items"][0]["options"], choices);
    assert_eq!(
        list["items"][0]["result"],
        json!({"result_id":result,"revision":revision})
    );
    let (status, other) = o.command("question.list", filter(&"cd".repeat(32))).await;
    assert_eq!(status, StatusCode::OK, "{other}");
    assert!(other["items"].as_array().unwrap().is_empty(), "{other}");
    // Text for a choice question, or a choice for a free-text one, is refused.
    let choice = |id: Uuid, option: &str| json!({"operation_id":Uuid::new_v4(),"params":{"decision_id":id,"expected_revision":"1","option_id":option}});
    for request in [
        answer(linked),
        choice(legacy, "drop_change"),
        choice(linked, "maybe"),
    ] {
        let (status, out) = o.command("question.answer", request).await;
        assert!(status.is_client_error(), "{status}: {out}");
    }
    let (status, out) = o
        .command("question.answer", choice(linked, "publish_new_branch"))
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["disposition"], "confirmed", "{out}");
    let (status, show) = o
        .command("question.show", json!({"params":{"decision_id":linked}}))
        .await;
    assert_eq!(status, StatusCode::OK, "{show}");
    assert_eq!(show["item"]["selected_option_id"], "publish_new_branch");
    assert_eq!(show["item"]["answer"], "Publish new branch");
    assert_eq!(show["item"]["decision_revision"], "2");
    let (status, out) = o
        .command("question.answer", choice(linked, "drop_change"))
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["disposition"], "conflict", "{out}");
    let revision: i64 =
        sqlx::query_scalar("SELECT decision_revision FROM question_decisions WHERE decision_id=$1")
            .bind(legacy)
            .fetch_one(&o.f.pool)
            .await
            .unwrap();
    assert_eq!(revision, 1, "the free-text question was not answered");
}
