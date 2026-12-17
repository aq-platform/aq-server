//! Owner questions and startup checkpoint exceptions escalated through the
//! ordinary supervisor entry point (`supervisor.owner_escalate` over the owner
//! bridge): one Discord prompt per decision revision with the decision's own
//! buttons, answered by button, threaded reply or AQ chat through the same
//! revision-checked action, which changes only that decision.
use super::*;
use crate::supervisor_turns::owner_gates::{button, discord_config, threaded};
use aq_server::test_support::{
    discord_fixture_dispatch, discord_fixture_publish, owner_gate_fixture_startup,
};
use std::sync::Arc;

/// [`owner`] with the owner's Discord binding configured.
async fn discord_owner() -> Owner {
    let mut o = owner().await;
    let discord = discord_config(o.f.user.id, o._dir.path());
    Arc::make_mut(&mut o.f.state.config).discord_decisions = Some(discord);
    o.owner = aq_server::build_admin_router(o.f.state.clone());
    o.machine = aq_server::build_worker_router_with_owner_app(o.f.state.clone(), o.owner.clone());
    o
}

/// A pending F5 question of a live attempt in `project`.
async fn question(o: &Owner, project: Uuid) -> Uuid {
    let (id, attempt, node, task) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at) VALUES($1,'decision-worker',$2,'test',1,now())")
        .bind(node).bind(Uuid::new_v4().to_string()).execute(&o.f.pool).await.unwrap();
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,TRUE,'{}')")
        .bind(attempt).bind(task).bind(node).bind(Uuid::new_v4()).bind(Uuid::new_v4()).execute(&o.f.pool).await.unwrap();
    sqlx::query("INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,project_id,workspace_id,task_id,session,attempt_generation,question,question_digest,subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,'{}',1,'May I run the migration?','test','1',1,'pending',2000000,$8,1000000)")
        .bind(id).bind(attempt).bind(Uuid::new_v4()).bind(node).bind(project).bind(o.workspace).bind(task).bind(Uuid::new_v4()).execute(&o.f.pool).await.unwrap();
    id
}

fn escalation(project: Uuid, decision: Uuid, revision: u64, choices: &[&str]) -> Value {
    json!({"project_id":project,"decision_id":decision,"revision":revision,
        "decision":"May the agent run the migration on staging?","choices":choices,
        "recommended_choice":choices[choices.len() - 1],"rationale":"rollback is untested"})
}

impl Owner {
    /// `supervisor.owner_escalate` as the global supervisor.
    async fn escalate(&self, params: Value) -> (StatusCode, Value) {
        self.command("supervisor.owner_escalate", json!({"params": params}))
            .await
    }

    async fn show(&self, decision: Uuid, revision: u64) -> Value {
        let (status, out) = self
            .command(
                "supervisor.owner_escalation.show",
                json!({"params":{"decision_id":decision,"revision":revision.to_string()}}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{out}");
        out
    }

    async fn event(&self, kind: &str, data: &Value) -> Option<Value> {
        discord_fixture_dispatch(&self.f.state, kind, data)
            .await
            .unwrap()
    }

    /// Supervisor inbox notices whose body starts with `prefix`.
    async fn notices(&self, prefix: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM mailbox_messages WHERE starts_with(body,$1)")
            .bind(prefix)
            .fetch_one(&self.f.pool)
            .await
            .unwrap()
    }

    async fn question_state(&self, decision: Uuid) -> (String, Option<String>, i64, Option<Value>) {
        sqlx::query_as(
            "SELECT state,answer,decision_revision,delivery FROM question_decisions WHERE decision_id=$1",
        )
        .bind(decision)
        .fetch_one(&self.f.pool)
        .await
        .unwrap()
    }
}

impl Owner {
    /// A task in Graph whose startup input is over its limit: its open
    /// startup exception.
    async fn startup_gate(&self, text: &str) -> (aq_admission::TaskRevision, Uuid) {
        let id = Uuid::new_v4();
        self.graph
            .nodes
            .lock()
            .unwrap()
            .insert(id, node(id, self.workspace, "task", 1));
        let task = aq_admission::TaskRevision {
            task_id: id,
            workspace_id: self.workspace,
            version: 1,
            content_revision: 1,
        };
        assert!(
            owner_gate_fixture_startup(&self.f.state, &task, self.project, text)
                .await
                .is_err()
        );
        let decision = sqlx::query_scalar(
            "SELECT owner_gate_decision FROM task_offer_refusals WHERE task_id=$1",
        )
        .bind(id)
        .fetch_one(&self.f.pool)
        .await
        .unwrap();
        (task, decision)
    }
}

fn custom_ids(prompt: &Value) -> Vec<(String, String)> {
    prompt["components"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| row["components"].as_array().unwrap())
        .map(|b| {
            (
                b["custom_id"].as_str().unwrap().to_owned(),
                b["label"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[tokio::test]
async fn escalated_question_gets_its_own_buttons_and_one_click_answers_only_it() {
    let o = discord_owner().await;
    let asked = question(&o, o.project).await;
    let untouched = question(&o, o.project).await;
    let choices = ["Approve the migration", "Hold for review"];

    // The escalation must name the decision's own project and open revision.
    for params in [
        escalation(o.project, asked, 2, &choices),
        escalation(o.other, asked, 1, &choices),
    ] {
        let (status, out) = o.escalate(params).await;
        assert_eq!(status, StatusCode::CONFLICT, "{out}");
    }
    let mut wrong_task = escalation(o.project, asked, 1, &choices);
    wrong_task["task_id"] = json!(Uuid::new_v4());
    assert_eq!(o.escalate(wrong_task).await.0, StatusCode::CONFLICT);

    let (status, out) = o.escalate(escalation(o.project, asked, 1, &choices)).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["outcome"], "notified", "{out}");
    assert_eq!(out["approval"], "none");
    assert_eq!(out["decision"]["kind"], "question");
    let link = out["decision"]["link"].as_str().unwrap().to_owned();
    assert_eq!(
        link,
        format!("http://127.0.0.1:8080/api/human/owner-decisions/{asked}")
    );
    assert_eq!(out["interactive"]["state"], "pending");
    // A retry replays; other content under the same revision conflicts.
    let (status, again) = o.escalate(escalation(o.project, asked, 1, &choices)).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["message_id"], out["message_id"]);
    let mut changed = escalation(o.project, asked, 1, &choices);
    changed["recommended_choice"] = json!(choices[0]);
    assert_eq!(o.escalate(changed).await.0, StatusCode::CONFLICT);

    // Discord refuses the first prompt: the supervisor is told once and the
    // escalation shows the failure.
    let failed = discord_fixture_publish(&o.f.state, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failed["decision_id"], json!(asked));
    let shown = o.show(asked, 1).await;
    assert_eq!(shown["interactive"]["state"], "failed", "{shown}");
    assert_eq!(shown["attention"], "interactive_delivery_failed");
    let failure = format!("Discord did not accept the owner prompt for question decision {asked}");
    assert_eq!(o.notices(&failure).await, 1);

    let prompt = discord_fixture_publish(&o.f.state, Some("700"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt["nonce"], failed["nonce"]);
    assert_eq!(
        custom_ids(&prompt),
        vec![
            (format!("aq-gate/{asked}/1/c1"), choices[0].to_owned()),
            (format!("aq-gate/{asked}/1/c2"), choices[1].to_owned()),
        ]
    );
    let content = prompt["content"].as_str().unwrap();
    for part in [
        format!("Decision {asked} revision 1: May the agent run the migration"),
        format!("AQ: {link}"),
        "Recommendation: Hold for review (rollback is untested)".into(),
    ] {
        assert!(content.contains(&part), "{part} in {content}");
    }
    // The receipt is persisted once; the unescalated question gets no prompt.
    assert!(
        discord_fixture_publish(&o.f.state, Some("701"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(o.notices(&failure).await, 1);
    let shown = o.show(asked, 1).await;
    assert_eq!(shown["interactive"]["state"], "sent");
    assert_eq!(shown["interactive"]["message_id"], "700");
    assert_eq!(shown["attention"], Value::Null);

    // Unauthorized and forged origins never reach the decision.
    let click = button(710, "700", asked, 1, "c1");
    for (pointer, wrong) in [
        ("/member/user/id", json!("777")),
        ("/guild_id", json!("777")),
        ("/message/id", json!("701")),
    ] {
        let mut forged = click.clone();
        *forged.pointer_mut(pointer).unwrap() = wrong;
        assert!(o.event("INTERACTION_CREATE", &forged).await.is_none());
    }
    // A button for another decision on this prompt is not this decision's.
    assert!(
        o.event(
            "INTERACTION_CREATE",
            &button(711, "700", untouched, 1, "c1")
        )
        .await
        .is_none()
    );
    let ambiguous = o
        .event(
            "MESSAGE_CREATE",
            &threaded(712, "700", "go ahead if staging is quiet"),
        )
        .await
        .unwrap();
    assert_eq!(ambiguous["disposition"], "clarify");
    assert_eq!(o.question_state(asked).await.0, "pending");

    let receipt = o.event("INTERACTION_CREATE", &click).await.unwrap();
    assert_eq!(receipt["disposition"], "answered", "{receipt}");
    assert!(
        receipt["acknowledgment"]
            .as_str()
            .unwrap()
            .contains("Approve the migration")
    );
    // Replay returns the same receipt; the event ID cannot be reused.
    assert_eq!(
        o.event("INTERACTION_CREATE", &click).await.unwrap(),
        receipt
    );
    let error = discord_fixture_dispatch(
        &o.f.state,
        "INTERACTION_CREATE",
        &button(710, "700", asked, 1, "c2"),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status(), StatusCode::CONFLICT);

    // The real transition: the question is answered at its revision and the
    // live attempt is woken by its wait. The other question is unchanged.
    let (state, answer, revision, delivery) = o.question_state(asked).await;
    assert_eq!(
        (state.as_str(), answer.as_deref(), revision),
        ("answered", Some(choices[0]), 2)
    );
    assert_eq!(delivery.unwrap()["kind"], "wait");
    let (state, answer, revision, _) = o.question_state(untouched).await;
    assert_eq!((state.as_str(), answer, revision), ("pending", None, 1));
    // The supervisor gets its wakeup.
    assert_eq!(
        o.notices(&format!("Owner decision {asked} answers")).await,
        1
    );

    // Superseded: a later click is stale and changes nothing.
    let stale = o
        .event("INTERACTION_CREATE", &button(713, "700", asked, 1, "c2"))
        .await
        .unwrap();
    assert_eq!(stale["disposition"], "stale");
    assert_eq!(o.question_state(asked).await.1.as_deref(), Some(choices[0]));

    // The escalation's link shows the actual decision, to the owner and to the
    // supervisor through the owner bridge.
    let path = format!("/api/human/owner-decisions/{asked}");
    let (status, view) = call(&o.owner, "GET", &path, As::Owner { csrf: false }, None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["kind"], "question");
    assert_eq!(view["open"], false);
    assert_eq!(view["revision"], 2);
    assert_eq!(view["discord_message_id"], "700");
    assert_eq!(view["delivery_failures"], 1);
    assert_eq!(view["outcome"]["disposition"], "answered");
    assert_eq!(view["choices"][0]["id"], "c1");
    let (status, bridged) = o.supervisor("GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{bridged}");
    assert_eq!(bridged["decision_id"], json!(asked));
    // An identical retry replays after the answer; a new revision of an
    // answered question is refused.
    let (status, replayed) = o.escalate(escalation(o.project, asked, 1, &choices)).await;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    assert_eq!(replayed["message_id"], out["message_id"]);
    assert_eq!(
        o.escalate(escalation(o.project, asked, 2, &choices))
            .await
            .0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn threaded_reply_and_supervisor_chat_share_the_action_and_ambiguity_asks() {
    let o = discord_owner().await;
    let choices = ["Approve now", "Approve after the checks", "Reject"];
    let threadq = question(&o, o.project).await;
    let (status, out) = o
        .escalate(escalation(o.project, threadq, 1, &choices))
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    discord_fixture_publish(&o.f.state, Some("800"))
        .await
        .unwrap()
        .unwrap();
    // Two approvals fit a go-ahead: AQ asks instead of picking one.
    let unclear = o
        .event("MESSAGE_CREATE", &threaded(801, "800", "Go ahead"))
        .await
        .unwrap();
    assert_eq!(unclear["disposition"], "clarify");
    assert!(
        unclear["acknowledgment"]
            .as_str()
            .unwrap()
            .contains("\"Approve now\", \"Approve after the checks\" or \"Reject\"")
    );
    let receipt = o
        .event(
            "MESSAGE_CREATE",
            &threaded(802, "800", "approve after the checks."),
        )
        .await
        .unwrap();
    assert_eq!(receipt["disposition"], "answered", "{receipt}");
    assert_eq!(
        o.question_state(threadq).await.1.as_deref(),
        Some("Approve after the checks")
    );

    // AQ chat lists the open escalated question with its own choices and
    // answers it through the same action.
    let chatq = question(&o, o.project).await;
    let single = ["Proceed with the migration", "Hold"];
    assert_eq!(
        o.escalate(escalation(o.project, chatq, 1, &single)).await.0,
        StatusCode::OK
    );
    let list = format!("/api/human/conversations/{}/decisions", o.f.conversation);
    let (status, listed) = call(&o.owner, "GET", &list, As::Owner { csrf: false }, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let items = listed["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{listed}");
    assert_eq!(items[0]["decision_id"], json!(chatq));
    assert_eq!(items[0]["kind"], "question");
    assert_eq!(items[0]["choices"][1]["label"], "Hold");
    let reply_path = format!(
        "/api/human/conversations/{}/decisions/{chatq}/reply",
        o.f.conversation
    );
    let reply = json!({"operation_id":Uuid::new_v4(),"expected_revision":1,"text":"Yes, go ahead"});
    // The supervisor cannot answer for the owner through the bridge.
    let (status, _) = o.supervisor("POST", &reply_path, Some(reply.clone())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, receipt) = call(
        &o.owner,
        "POST",
        &reply_path,
        As::Owner { csrf: true },
        Some(reply.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["disposition"], "answered");
    let (_, replayed) = call(
        &o.owner,
        "POST",
        &reply_path,
        As::Owner { csrf: true },
        Some(reply),
    )
    .await;
    assert_eq!(replayed, receipt);
    assert_eq!(
        o.question_state(chatq).await.1.as_deref(),
        Some("Proceed with the migration")
    );

    // Six creator choices fit Discord's five buttons per row.
    let wide = question(&o, o.other).await;
    let six = ["Approve", "Hold", "Retry", "Split", "Defer", "Reject"];
    assert_eq!(
        o.escalate(escalation(o.other, wide, 1, &six)).await.0,
        StatusCode::OK
    );
    let prompt = discord_fixture_publish(&o.f.state, Some("805"))
        .await
        .unwrap()
        .unwrap();
    let rows = prompt["components"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row["components"].as_array().unwrap().len())
            .collect::<Vec<_>>(),
        vec![5, 1]
    );
    assert_eq!(
        custom_ids(&prompt)[5],
        (format!("aq-gate/{wide}/1/c6"), "Reject".to_owned())
    );

    // Superseded through the dashboard's own answer: the prompt goes stale.
    let dashq = question(&o, o.project).await;
    o.escalate(escalation(o.project, dashq, 1, &single)).await;
    discord_fixture_publish(&o.f.state, Some("810"))
        .await
        .unwrap()
        .unwrap();
    let operation = Uuid::new_v4();
    let (status, out) = o
        .command(
            "question.answer",
            json!({"operation_id":operation,"params":{"decision_id":dashq,"expected_revision":"1","answer":"Not yet"}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let stale = o
        .event("INTERACTION_CREATE", &button(811, "810", dashq, 1, "c1"))
        .await
        .unwrap();
    assert_eq!(stale["disposition"], "stale");
    assert_eq!(o.question_state(dashq).await.1.as_deref(), Some("Not yet"));
    assert_eq!(o.notices(&format!("Owner decision {dashq}")).await, 0);
}

#[tokio::test]
async fn escalated_startup_exception_keeps_one_prompt_and_releases_only_its_gate() {
    let o = discord_owner().await;
    let text = "s".repeat(5000);
    let (task, decision) = o.startup_gate(&text).await;
    let (other_task, other) = o.startup_gate(&text).await;

    let choices = ["Allow the larger startup input", "Keep it blocked"];
    let mut wrong_task = escalation(o.project, decision, 1, &choices);
    wrong_task["task_id"] = json!(other_task.task_id);
    assert_eq!(o.escalate(wrong_task).await.0, StatusCode::CONFLICT);
    let (status, out) = o
        .escalate(escalation(o.project, decision, 1, &choices))
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["decision"]["kind"], "startup");
    assert_eq!(out["decision"]["task_id"], json!(task.task_id));
    // The exception's own two choices are its buttons.
    assert_eq!(
        out["decision"]["choices"],
        json!(["Allow this startup input", "Keep blocked"])
    );

    let mut prompts = std::collections::HashMap::new();
    for message in ["900", "901"] {
        let prompt = discord_fixture_publish(&o.f.state, Some(message))
            .await
            .unwrap()
            .unwrap();
        let id: Uuid = serde_json::from_value(prompt["decision_id"].clone()).unwrap();
        prompts.insert(id, (message, prompt));
    }
    assert!(
        discord_fixture_publish(&o.f.state, Some("902"))
            .await
            .unwrap()
            .is_none()
    );
    let (message, prompt) = &prompts[&decision];
    assert_eq!(
        custom_ids(prompt),
        vec![
            (
                format!("aq-gate/{decision}/1/allow"),
                "Allow this startup input".into()
            ),
            (
                format!("aq-gate/{decision}/1/keep_blocked"),
                "Keep blocked".into()
            ),
        ]
    );
    let content = prompt["content"].as_str().unwrap();
    assert!(content.contains(&format!("Decision {decision} revision 1")));
    assert!(content.contains("bytes of startup context"));
    assert!(content.contains(&format!("/api/human/owner-decisions/{decision}")));
    // The escalation and the reply refer to the same, single Discord message.
    assert_eq!(
        o.show(decision, 1).await["interactive"]["message_id"],
        *message
    );
    // The unescalated exception keeps the plain startup prompt.
    assert!(
        !prompts[&other].1["content"]
            .as_str()
            .unwrap()
            .contains("Decision ")
    );

    let receipt = o
        .event(
            "INTERACTION_CREATE",
            &button(910, message, decision, 1, "allow"),
        )
        .await
        .unwrap();
    assert_eq!(receipt["disposition"], "released", "{receipt}");
    assert_eq!(
        o.notices(&format!("Owner decision {decision} allows"))
            .await,
        1
    );
    // Downstream readiness: the exact input now starts; the other exception
    // is still attached and still refuses.
    assert!(
        owner_gate_fixture_startup(&o.f.state, &task, o.project, &text)
            .await
            .is_ok()
    );
    let attached: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task_offer_refusals WHERE owner_gate_decision=$1")
            .bind(other)
            .fetch_one(&o.f.pool)
            .await
            .unwrap();
    assert_eq!(attached, 1);
    assert!(
        owner_gate_fixture_startup(&o.f.state, &other_task, o.project, &text)
            .await
            .is_err()
    );
    // The hard limit is independent of any owner decision.
    assert!(
        owner_gate_fixture_startup(&o.f.state, &task, o.project, &"x".repeat(1024 * 1024))
            .await
            .is_err()
    );
    let path = format!("/api/human/owner-decisions/{decision}");
    let (status, view) = call(&o.owner, "GET", &path, As::Owner { csrf: false }, None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["kind"], "startup");
    assert_eq!(view["outcome"]["disposition"], "released");
    assert_eq!(view["discord_message_id"], *message);
    assert_eq!(
        o.escalate(escalation(o.project, decision, 1, &choices))
            .await
            .0,
        StatusCode::OK
    );
    // The released exception is not open at a new revision.
    assert_eq!(
        o.escalate(escalation(o.project, decision, 2, &choices))
            .await
            .0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn discord_choice_for_a_typed_question_records_the_creator_option_id() {
    let o = discord_owner().await;
    let asked = question(&o, o.project).await;
    let options = json!([
        {"option_id":"ship_staging","label":"Deploy to staging"},
        {"option_id":"wait_review","label":"Wait for review"}
    ]);
    sqlx::query("UPDATE question_decisions SET options=$2 WHERE decision_id=$1")
        .bind(asked)
        .bind(options)
        .execute(&o.f.pool)
        .await
        .unwrap();
    let unrelated = escalation(
        o.project,
        asked,
        1,
        &["Deploy to production", "Wait for review"],
    );
    assert_eq!(o.escalate(unrelated).await.0, StatusCode::CONFLICT);
    let requested = escalation(
        o.project,
        asked,
        1,
        &["Deploy to staging", "Wait for review"],
    );
    assert_eq!(o.escalate(requested).await.0, StatusCode::OK);
    let prompt = discord_fixture_publish(&o.f.state, Some("700"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(custom_ids(&prompt)[0].1, "Deploy to staging");
    let click = button(710, "700", asked, 1, "c1");
    assert!(o.event("INTERACTION_CREATE", &click).await.is_some());
    let recorded: (String, String, i64) = sqlx::query_as(
        "SELECT selected_option_id,answer,decision_revision FROM question_decisions WHERE decision_id=$1"
    ).bind(asked).fetch_one(&o.f.pool).await.unwrap();
    assert_eq!(
        recorded,
        ("ship_staging".into(), "Deploy to staging".into(), 2)
    );
}

#[tokio::test]
async fn ten_full_length_choices_reach_the_owner_and_record_the_last_option() {
    let o = discord_owner().await;
    let asked = question(&o, o.project).await;
    let labels: Vec<_> = (0..10).map(|i| format!("{i}{}", "x".repeat(199))).collect();
    let options: Vec<_> = labels
        .iter()
        .enumerate()
        .map(|(i, label)| json!({"option_id":format!("option_{i}"),"label":label}))
        .collect();
    sqlx::query("UPDATE question_decisions SET options=$2 WHERE decision_id=$1")
        .bind(asked)
        .bind(json!(options))
        .execute(&o.f.pool)
        .await
        .unwrap();
    let labels_ref: Vec<_> = labels.iter().map(String::as_str).collect();
    let (status, result) = o
        .escalate(escalation(o.project, asked, 1, &labels_ref))
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let prompt = discord_fixture_publish(&o.f.state, Some("700"))
        .await
        .unwrap()
        .unwrap();
    let buttons = custom_ids(&prompt);
    assert_eq!(buttons.len(), 10);
    assert!(
        buttons
            .iter()
            .all(|(_, label)| label.encode_utf16().count() <= 80)
    );
    let click = button(711, "700", asked, 1, "c10");
    assert!(o.event("INTERACTION_CREATE", &click).await.is_some());
    let recorded: (String, String) = sqlx::query_as(
        "SELECT selected_option_id,answer FROM question_decisions WHERE decision_id=$1",
    )
    .bind(asked)
    .fetch_one(&o.f.pool)
    .await
    .unwrap();
    assert_eq!(recorded, ("option_9".into(), labels[9].clone()));
}
