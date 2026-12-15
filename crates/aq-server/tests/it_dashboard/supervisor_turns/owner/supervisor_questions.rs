//! Supervisors ask the owner through questions with choices (owner decision
//! 2026-12-09): `question.ask` for the global supervisor and, within its own
//! project, a project supervisor; `supervisor.owner_escalate` naming no AQ
//! decision records the same question. The owner answers with a choice or in
//! free text, and the answer reaches the asking supervisor's inbox once.
use super::*;

fn ask(project: Uuid, operation: Uuid, choices: &[&str]) -> Value {
    json!({"params":{"project_id":project,"operation_id":operation,
        "question":"Ship the release with the known migration risk?","choices":choices,
        "recommended_choice":choices.last().copied().unwrap_or("Hold"),
        "rationale":"rollback is untested"}})
}

impl Owner {
    /// The stored supervisor question: who asked, its options and the
    /// recommended option.
    async fn asked(&self, decision: Uuid) -> (Option<String>, Value, Option<String>) {
        sqlx::query_as(
            "SELECT asked_by,options,recommended_option_id FROM question_decisions WHERE decision_id=$1",
        )
        .bind(decision)
        .fetch_one(&self.f.pool)
        .await
        .unwrap()
    }

    /// Answer notices for `decision` in the inbox of `conversation`.
    async fn answers_in(&self, conversation: Uuid, decision: Uuid) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM mailbox_messages m
             JOIN supervisor_conversation_ids c ON c.inbox_id=m.thread_id
             WHERE c.conversation_id=$1 AND starts_with(m.body,$2)
               AND m.sender->>'kind'='system'
               AND m.sender->>'component'='supervisor_question_answer'",
        )
        .bind(conversation)
        .bind(format!(
            "Owner answer to your question (decision {decision}"
        ))
        .fetch_one(&self.f.pool)
        .await
        .unwrap()
    }

    /// The owner's open question list item for `decision`.
    async fn listed(&self, decision: Uuid) -> Value {
        let (status, list) = call(
            &self.owner,
            "GET",
            "/api/questions/decisions",
            As::Owner { csrf: false },
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["decision_id"] == json!(decision))
            .cloned()
            .unwrap_or_else(|| panic!("{decision} not in {list}"))
    }
}

fn decision_of(out: &Value) -> Uuid {
    out["decision_id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn the_global_supervisor_asks_with_choices_and_a_recommendation() {
    let o = owner().await;
    let operation = Uuid::new_v4();
    let choices = ["Release now", "Hold for the migration test"];
    let (status, out) = o
        .command("question.ask", ask(o.project, operation, &choices))
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["decision"]["kind"], "question", "{out}");
    assert_eq!(out["decision_revision"], "1");
    assert_eq!(out["outcome"], "notified", "{out}");
    let decision = decision_of(&out);
    let (asker, options, recommended) = o.asked(decision).await;
    assert_eq!(asker.as_deref(), Some("global_supervisor"));
    assert_eq!(options[1]["label"], choices[1]);
    assert_eq!(recommended.as_deref(), Some("c2"));
    // A retry with the same operation replays the same question.
    let (status, again) = o
        .command("question.ask", ask(o.project, operation, &choices))
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(decision_of(&again), decision);
    assert_eq!(again["message_id"], out["message_id"]);

    let item = o.listed(decision).await;
    assert_eq!(item["asked_by"], "global_supervisor", "{item}");
    assert_eq!(item["task_id"], Value::Null);
    assert_eq!(item["options"][0]["label"], choices[0]);
    assert_eq!(item["recommended_option_id"], "c2");
    assert_eq!(item["recommendation_reason"], "rollback is untested");
    // The supervisor sees it through question.list too.
    let (status, list) = o.command("question.list", json!({"params":{}})).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["decision_id"] == json!(decision)),
        "{list}"
    );
}

#[tokio::test]
async fn a_project_supervisor_asks_only_for_its_own_project() {
    let o = project_owner().await;
    let choices = ["Merge", "Wait"];
    let (status, out) = o
        .command("question.ask", ask(o.project, Uuid::new_v4(), &choices))
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let decision = decision_of(&out);
    assert_eq!(
        o.asked(decision).await.0.as_deref(),
        Some("project_supervisor")
    );
    assert_eq!(o.listed(decision).await["asked_by"], "project_supervisor");

    let (status, refused) = o
        .command("question.ask", ask(o.other, Uuid::new_v4(), &choices))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM question_decisions WHERE project_id=$1")
            .bind(o.other)
            .fetch_one(&o.f.pool)
            .await
            .unwrap();
    assert_eq!(count, 0);
    // supervisor.owner_escalate stays the global supervisor's.
    let escalation = json!({"params":{"project_id":o.project,"decision_id":Uuid::new_v4(),
        "revision":1,"decision":"Merge?","choices":choices,"recommended_choice":"Wait"}});
    let (status, _) = o.command("supervisor.owner_escalate", escalation).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn an_escalation_naming_no_decision_records_a_question() {
    let o = owner().await;
    let decision = Uuid::new_v4();
    let task = Uuid::new_v4();
    let params = json!({"project_id":o.project,"task_id":task,"decision_id":decision,"revision":1,
        "decision":"May the agent drop the legacy table?","choices":["Drop it","Keep it"],
        "recommended_choice":"Keep it","rationale":"a reader still uses it"});
    let (status, out) = o
        .command(
            "supervisor.owner_escalate",
            json!({"params": params.clone()}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["decision"]["kind"], "question", "{out}");
    assert_eq!(out["decision"]["task_id"], json!(task));
    let item = o.listed(decision).await;
    assert_eq!(item["question"], "May the agent drop the legacy table?");
    assert_eq!(item["task_id"], json!(task));
    assert_eq!(item["options"][1]["label"], "Keep it");
    assert_eq!(item["recommended_option_id"], "c2");
    assert_eq!(item["asked_by"], "global_supervisor");
    // A retry replays; other content under the same revision conflicts.
    let (status, again) = o
        .command(
            "supervisor.owner_escalate",
            json!({"params": params.clone()}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["message_id"], out["message_id"]);
    let mut changed = params;
    changed["recommended_choice"] = json!("Drop it");
    let (status, _) = o
        .command("supervisor.owner_escalate", json!({"params": changed}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_question_needs_two_choices_and_the_owner_may_answer_in_free_text() {
    let o = owner().await;
    for (name, params) in [
        (
            "question.ask",
            ask(o.project, Uuid::new_v4(), &["Only one"]),
        ),
        ("question.ask", ask(o.project, Uuid::new_v4(), &[])),
        (
            "supervisor.owner_escalate",
            json!({"params":{"project_id":o.project,"decision_id":Uuid::new_v4(),"revision":1,
                "decision":"Ship?","choices":["Ship"],"recommended_choice":"Ship"}}),
        ),
    ] {
        let (status, out) = o.command(name, params).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {out}");
        assert_eq!(out["code"], "question_choices_required", "{out}");
        assert!(
            out["message"]
                .as_str()
                .unwrap()
                .contains("needs 2 to 10 choices"),
            "{out}"
        );
    }

    let (_, out) = o
        .command(
            "question.ask",
            ask(o.project, Uuid::new_v4(), &["Release", "Hold"]),
        )
        .await;
    let decision = decision_of(&out);
    let operation = Uuid::new_v4();
    let answer = json!({"operation_id":operation,"params":{"decision_id":decision,
        "expected_revision":"1","answer":"Neither: release on Monday"}});
    let (status, out) = o.command("question.answer", answer).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["disposition"], "confirmed", "{out}");
    let (state, text, selected): (String, String, Option<String>) = sqlx::query_as(
        "SELECT state,answer,selected_option_id FROM question_decisions WHERE decision_id=$1",
    )
    .bind(decision)
    .fetch_one(&o.f.pool)
    .await
    .unwrap();
    assert_eq!(
        (state.as_str(), text.as_str(), selected),
        ("answered", "Neither: release on Monday", None)
    );
    assert_eq!(o.answers_in(o.f.conversation, decision).await, 1);
}

/// The answer goes to the asking supervisor's inbox once (here a project
/// supervisor's, not the global one's), and closes the escalation episode.
#[tokio::test]
async fn the_answer_reaches_the_asking_supervisor_once_and_closes_the_episode() {
    let o = project_owner().await;
    let (status, out) = o
        .command(
            "question.ask",
            ask(o.project, Uuid::new_v4(), &["Merge", "Wait"]),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let decision = decision_of(&out);
    // A dismissal keeps this pending question answerable and the escalation open.
    let id = format!("supervisor_question:{decision}:{}", o.project);
    assert_eq!(o.clear_question(&id, "1").await.0, StatusCode::OK);
    assert_eq!(o.answers_in(o.f.conversation, decision).await, 0);
    // The project supervisor cannot read the escalation itself (no project in
    // the path); the owner can.
    let path = format!("/api/owner-escalations/{decision}/revisions/1");
    let (status, shown) = call(&o.owner, "GET", &path, As::Owner { csrf: false }, None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["open"], true);
    let show = json!({"params":{"decision_id":decision,"revision":"1"}});
    let (status, _) = o.command("supervisor.owner_escalation.show", show).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let operation = Uuid::new_v4();
    let body = json!({"kind":"question.answer","operation_id":operation,
        "subject":{"type":"decision","id":decision,"revision":"1"},
        "expected_versions":{"decision":"1"},
        "payload":{"operation_id":operation,"expected_revision":"1","option_id":"c1"}});
    for _ in 0..2 {
        let (status, out) = call(
            &o.owner,
            "POST",
            "/api/v1/actions",
            As::Owner { csrf: true },
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{out}");
        assert_eq!(out["data"]["disposition"], "confirmed", "{out}");
    }
    assert_eq!(o.answers_in(o.f.conversation, decision).await, 1);
    let global: Uuid =
        sqlx::query_scalar("SELECT conversation_id FROM global_supervisor_conversation")
            .fetch_one(&o.f.pool)
            .await
            .unwrap();
    assert_eq!(o.answers_in(global, decision).await, 0);
    let (delivery, selected): (Value, Option<String>) = sqlx::query_as(
        "SELECT delivery,selected_option_id FROM question_decisions WHERE decision_id=$1",
    )
    .bind(decision)
    .fetch_one(&o.f.pool)
    .await
    .unwrap();
    assert_eq!(delivery["kind"], "supervisor_inbox", "{delivery}");
    assert_eq!(selected.as_deref(), Some("c1"));
    let body: String = sqlx::query_scalar("SELECT body FROM mailbox_messages WHERE message_id=$1")
        .bind(
            delivery["message_id"]
                .as_str()
                .unwrap()
                .parse::<Uuid>()
                .unwrap(),
        )
        .fetch_one(&o.f.pool)
        .await
        .unwrap();
    assert!(body.ends_with("\n\nMerge"), "{body}");
    let (status, shown) = call(&o.owner, "GET", &path, As::Owner { csrf: false }, None).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["open"], false, "{shown}");
    assert_eq!(o.clear_question(&id, "1").await.0, StatusCode::CONFLICT);
    assert_eq!(
        o.inbox_get("/api/questions/decisions?state=closed").await["items"][0]["decision_id"],
        json!(decision)
    );
    assert_eq!(
        o.inbox_get("/api/questions/decisions?dismissed_only=true")
            .await["items"],
        json!([])
    );
    // The owner's list shows it answered, delivered to the supervisor inbox.
    let (status, closed) = call(
        &o.owner,
        "GET",
        &format!("/api/questions/decisions/{decision}"),
        As::Owner { csrf: false },
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["item"]["delivery"]["kind"], "supervisor_inbox");
}

/// A text-only escalation recorded before supervisor questions is not
/// converted: its retry replays the notification and records no question.
#[tokio::test]
async fn a_retry_of_an_earlier_text_only_escalation_stays_a_notification() {
    let o = owner().await;
    let decision = Uuid::new_v4();
    let params = json!({"project_id":o.project,"decision_id":decision,"revision":1,
        "decision":"Rotate the deploy key?","choices":["Rotate","Wait"],"recommended_choice":"Wait"});
    let policy = aq_server::notifications::policy::Policy::new(
        aq_server::notifications::api::service(&o.f.state),
    );
    let earlier = policy
        .escalate_to_owner(serde_json::from_value(params.clone()).unwrap())
        .await
        .unwrap();
    let (status, out) = o
        .command("supervisor.owner_escalate", json!({"params": params}))
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["message_id"], earlier["message_id"]);
    assert_eq!(out["decision"], Value::Null, "{out}");
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM question_decisions WHERE decision_id=$1")
            .bind(decision)
            .fetch_one(&o.f.pool)
            .await
            .unwrap();
    assert_eq!(count, 0);
}

impl Owner {
    async fn clear_question(&self, id: &str, revision: &str) -> (StatusCode, Value) {
        call(
            &self.owner,
            "POST",
            &format!("/api/v1/attention/{}/dismiss", id.replace(':', "%3A")),
            As::Owner { csrf: true },
            Some(json!({"expected_revision":revision})),
        )
        .await
    }
    async fn inbox_get(&self, path: &str) -> Value {
        let (status, body) = call(&self.owner, "GET", path, As::Owner { csrf: false }, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
    async fn question_badge(&self) -> Value {
        let data = self.inbox_get("/api/v1/overview").await;
        data["data"]["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["source"] == "questions")
            .unwrap()["total"]["value"]
            .clone()
    }
}

#[tokio::test]
async fn supervisor_inbox_dismissals_are_explicit_personal_and_paged_before_limit() {
    let o = owner().await;
    let project = o.project;
    for _ in 0..3 {
        let (status, out) = o
            .command("question.ask", ask(project, Uuid::new_v4(), &["A", "B"]))
            .await;
        assert_eq!(status, StatusCode::OK, "{out}");
    }
    let open = "/api/questions/decisions?state=open";
    let hidden = "/api/questions/decisions?state=open&dismissed_only=true";
    let all = o.inbox_get(open).await;
    let items = all["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    let first = decision_of(&items[0]);
    let second = decision_of(&items[1]);
    let id = format!("supervisor_question:{first}:{project}");
    let reminder = format!("question:{first}:{project}");
    // Earlier Overview-only dismissals do not carry over into Decisions.
    assert_eq!(o.clear_question(&reminder, "1").await.0, StatusCode::OK);
    assert_eq!(o.inbox_get(open).await["items"], all["items"]);
    assert_eq!(o.inbox_get(hidden).await["items"], json!([]));
    assert_eq!(o.question_badge().await, 3);
    for (key, rev) in [
        (&id, "2"),
        (&format!("supervisor_question:{first}:{}", o.other), "1"),
    ] {
        let (status, error) = o.clear_question(key, rev).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "attention_revision_changed");
    }
    let path = format!("/api/v1/attention/{id}/dismiss");
    let body = Some(json!({"expected_revision":"1"}));
    assert!(
        !o.supervisor("POST", &path, body.clone())
            .await
            .0
            .is_success()
    );
    assert!(
        !call(&o.owner, "POST", &path, As::Owner { csrf: false }, body)
            .await
            .0
            .is_success()
    );
    let (status, receipt) = o.clear_question(&id, "1").await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["attention_id"], id);
    assert_eq!(o.clear_question(&id, "1").await.1, receipt);
    assert_eq!(
        o.clear_question(&format!("supervisor_question:{second}:{project}"), "1")
            .await
            .0,
        StatusCode::OK
    );
    let page = o.inbox_get(&format!("{open}&limit=1")).await;
    assert_eq!(page["items"], json!([items[2]]));
    assert_eq!(page["next_cursor"], Value::Null);
    assert_eq!(o.question_badge().await, 1);
    let attention = o.inbox_get("/api/v1/attention?kind=question").await;
    assert_eq!(attention["data"]["items"].as_array().unwrap().len(), 1);
    let page = o.inbox_get(&format!("{hidden}&limit=1")).await;
    assert_eq!(page["items"], json!([items[0]]));
    let cursor = page["next_cursor"].as_str().unwrap();
    let next = o
        .inbox_get(&format!("{hidden}&limit=1&cursor={cursor}"))
        .await;
    assert_eq!(next["items"], json!([items[1]]));
    assert_eq!(next["next_cursor"], Value::Null);
    let mismatch = format!("{open}&limit=1&cursor={cursor}");
    assert_eq!(
        call(&o.owner, "GET", &mismatch, As::Owner { csrf: false }, None)
            .await
            .0,
        StatusCode::GONE
    );
    assert_eq!(
        o.inbox_get(&format!("/api/questions/decisions/{first}"))
            .await["item"],
        items[0]
    );
    let (_, supervisor) = o.command("question.list", json!({"params":{}})).await;
    assert_eq!(supervisor["items"], all["items"]);
    assert_eq!(o.answers_in(o.f.conversation, first).await, 0);
    let keys: Vec<String> =
        sqlx::query_scalar("SELECT attention_id FROM dashboard_attention_dismissals")
            .fetch_all(&o.f.pool)
            .await
            .unwrap();
    assert_eq!(keys.len(), 4);
    assert!(keys.contains(&format!("question:{second}:{project}")));
    // A second owner has a separate inbox.
    let email = "second-owner@localhost";
    sqlx::query("INSERT INTO users(id,email,role,issuer,subject,created_at) VALUES($1,$2,'owner','dev',$2,now())")
        .bind(Uuid::new_v4()).bind(email).execute(&o.f.pool).await.unwrap();
    let request = Request::get(open)
        .header("x-aq-dev-email", email)
        .body(Body::empty())
        .unwrap();
    let response = o.owner.clone().oneshot(request).await.unwrap();
    let other: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(other["items"], all["items"], "{other}");
    sqlx::query("UPDATE question_decisions SET decision_revision=2 WHERE decision_id=$1")
        .bind(first)
        .execute(&o.f.pool)
        .await
        .unwrap();
    assert_eq!(o.listed(first).await["decision_revision"], "2");
    assert_eq!(o.question_badge().await, 2);
    assert_eq!(o.inbox_get(hidden).await["items"], json!([items[1]]));
    assert_eq!(o.clear_question(&id, "1").await.0, StatusCode::CONFLICT);
}
