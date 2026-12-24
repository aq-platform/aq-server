//! Creator-defined question choices and exact Results links: an agent asks a
//! choice question linked to one result revision, the owner reads it from the
//! inbox, its detail or the exact result revision, answers one option at the
//! decision revision, and the waiting attempt resumes once with that choice.
use super::*;
use aq_server::agent_access::{questions, waits};
use aq_server::dashboard_api::contract::{QuestionInboxDetail, QuestionInboxPage};
use axum::http::StatusCode;
use serde_json::Value;
use tower::ServiceExt;

const OWNER: &str = "owner@localhost";
const RESTORE: (&str, &str) = ("restore_branch", "Restore branch");
const PUBLISH: (&str, &str) = ("publish_new_branch", "Publish new branch");
const DROP: (&str, &str) = ("drop_change", "Drop change");

fn options(pairs: &[(&str, &str)]) -> Vec<questions::ChoiceOption> {
    pairs
        .iter()
        .map(|(id, label)| questions::ChoiceOption {
            option_id: (*id).into(),
            label: (*label).into(),
            checkpoint_action: None,
            workspace_approval: None,
        })
        .collect()
}
fn delivery_choices() -> Vec<questions::ChoiceOption> {
    options(&[RESTORE, PUBLISH, DROP])
}
async fn call(app: &axum::Router, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let request = axum::http::Request::builder()
        .uri(path)
        .method(if body.is_some() { "POST" } else { "GET" })
        .header("x-aq-dev-email", OWNER)
        .header("x-aq-request", "1")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            body.map(|b| b.to_string()).unwrap_or_default(),
        ))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"text": String::from_utf8_lossy(&bytes)})),
    )
}
/// The dashboard's `question.answer` request at `revision`.
fn action(decision: Uuid, operation: Uuid, revision: &str, payload: Value) -> Value {
    let mut payload = payload;
    payload["operation_id"] = json!(operation);
    payload["expected_revision"] = json!(revision);
    json!({"operation_id":operation,"kind":"question.answer",
        "subject":{"type":"decision","id":decision,"revision":revision},
        "expected_versions":{"decision":revision},"payload":payload})
}
async fn count(pool: &sqlx::PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

struct Choice {
    env: ReviewEnv,
    pool: sqlx::PgPool,
    app: axum::Router,
    result_id: Uuid,
    revision: String,
}
impl Choice {
    async fn new() -> Self {
        let env = Box::pin(review_env(1)).await;
        let pool = env.f.db.pool().await;
        let (result_id, revision): (Uuid, String) = sqlx::query_as(
            "SELECT result_id,report_revision FROM result_revision_pins WHERE report_id=$1",
        )
        .bind(env.report.report_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let app = aq_server::build_admin_router(env.f.state.clone());
        Self {
            env,
            pool,
            app,
            result_id,
            revision,
        }
    }
    fn link(&self) -> questions::ResultLink {
        questions::ResultLink {
            result_id: self.result_id,
            revision: self.revision.clone(),
        }
    }
    async fn ask(
        &self,
        operation: Uuid,
        shape: &questions::QuestionShape,
    ) -> std::result::Result<Value, &'static str> {
        questions::ask_with(
            &self.env.f.state,
            self.env.f.node.node_id,
            self.env.report.binding.attempt_id,
            questions::Submission::new(
                operation,
                "The checkpoint branch diverged. How should this change be delivered?",
            ),
            shape,
        )
        .await
        .map_err(|e| e.0)
    }
    /// A further question of the same task, recorded directly: one attempt
    /// holds one wait, and the read projects rows, not waits.
    async fn record(&self, like: Uuid, text: &str, link: Option<(Uuid, &str)>) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,project_id,workspace_id,task_id,session,attempt_generation,question,question_digest,subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms,result_id,result_revision) SELECT $1,attempt_id,$2,node_id,project_id,workspace_id,task_id,session,attempt_generation,$3,'sha256:test',subject_revision,1,'pending',expires_at_ms,$4,created_at_ms+1,$5,$6 FROM question_decisions WHERE decision_id=$7")
            .bind(id)
            .bind(Uuid::new_v4())
            .bind(text)
            .bind(Uuid::new_v4())
            .bind(link.map(|(r, _)| r))
            .bind(link.map(|(_, v)| v))
            .bind(like)
            .execute(&self.pool)
            .await
            .unwrap();
        id
    }
}

#[tokio::test]
async fn choice_question_from_creation_to_answer_resumes_the_waiting_attempt() {
    let c = Choice::new().await;
    refuses_invalid_choice_questions(&c).await;
    let operation = Uuid::new_v4();
    let shape = questions::QuestionShape {
        options: Some(delivery_choices()),
        result: Some(c.link()),
    };
    let asked = c.ask(operation, &shape).await.unwrap();
    assert_eq!(asked["state"], "pending");
    assert_eq!(asked["options"], json!(delivery_choices()));
    assert_eq!(
        asked["result"],
        json!({"result_id":c.result_id,"revision":c.revision})
    );
    // Replay returns the same decision; changed choices or link conflict.
    assert_eq!(c.ask(operation, &shape).await.unwrap(), asked);
    for changed in [
        questions::QuestionShape {
            options: Some(options(&[PUBLISH, RESTORE, DROP])),
            result: Some(c.link()),
        },
        questions::QuestionShape {
            options: Some(delivery_choices()),
            result: None,
        },
        questions::QuestionShape::default(),
    ] {
        assert_eq!(c.ask(operation, &changed).await, Err("id_conflict"));
    }
    assert_eq!(
        count(&c.pool, "SELECT count(*) FROM question_decisions").await,
        1
    );
    let decision: Uuid = asked["decision_id"].as_str().unwrap().parse().unwrap();
    let wait: Uuid = asked["wait_id"].as_str().unwrap().parse().unwrap();
    let other_revision = "0".repeat(64);
    let legacy = c
        .record(decision, "Keep the legacy lease format?", None)
        .await;
    let irrelevant = c
        .record(
            decision,
            "Was the earlier revision right?",
            Some((c.result_id, &other_revision)),
        )
        .await;
    reads_the_linked_question(&c, decision, legacy, irrelevant).await;
    let receipt = answers_one_choice(&c, decision).await;
    legacy_questions_keep_free_text(&c, legacy).await;
    reopens_the_recorded_choice(&c, decision, &receipt).await;
    resumes_the_waiter_once(&c, decision, wait).await;
}

async fn refuses_invalid_choice_questions(c: &Choice) {
    let waits = count(&c.pool, "SELECT count(*) FROM agent_waits").await;
    let long_label = "x".repeat(201);
    let eleven: Vec<(String, String)> = (0..11)
        .map(|n| (format!("option_{n}"), format!("Option {n}")))
        .collect();
    let eleven: Vec<(&str, &str)> = eleven
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    for (name, choices) in [
        ("one option", options(&[RESTORE])),
        ("eleven options", options(&eleven)),
        (
            "duplicate id",
            options(&[RESTORE, ("restore_branch", "Other")]),
        ),
        (
            "duplicate label",
            options(&[RESTORE, ("restore_again", "  restore BRANCH ")]),
        ),
        ("uppercase id", options(&[("Restore", "Restore"), DROP])),
        (
            "long label",
            options(&[("restore", long_label.as_str()), DROP]),
        ),
        ("blank label", options(&[("restore", "  "), DROP])),
    ] {
        let shape = questions::QuestionShape {
            options: Some(choices),
            result: None,
        };
        assert_eq!(
            c.ask(Uuid::new_v4(), &shape).await,
            Err("invalid_request"),
            "{name}"
        );
    }
    let bad_revision = questions::QuestionShape {
        options: None,
        result: Some(questions::ResultLink {
            result_id: c.result_id,
            revision: "XYZ".into(),
        }),
    };
    assert_eq!(
        c.ask(Uuid::new_v4(), &bad_revision).await,
        Err("invalid_request")
    );
    // A link must name a retained result revision of the caller's project.
    for (result_id, revision) in [
        (c.result_id, "0".repeat(64)),
        (Uuid::new_v4(), c.revision.clone()),
    ] {
        let shape = questions::QuestionShape {
            options: Some(delivery_choices()),
            result: Some(questions::ResultLink {
                result_id,
                revision,
            }),
        };
        assert_eq!(c.ask(Uuid::new_v4(), &shape).await, Err("not_found"));
    }
    assert_eq!(
        count(&c.pool, "SELECT count(*) FROM question_decisions").await,
        0
    );
    assert_eq!(
        count(&c.pool, "SELECT count(*) FROM agent_waits").await,
        waits
    );
}

async fn reads_the_linked_question(c: &Choice, decision: Uuid, legacy: Uuid, irrelevant: Uuid) {
    let project = c.env.f.selection.lineage.project_id;
    let exact = format!(
        "/api/questions/decisions?state=open&project_id={project}&result_id={}&result_revision={}",
        c.result_id, c.revision
    );
    let (status, page) = call(&c.app, &exact, None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let typed: QuestionInboxPage = serde_json::from_value(page.clone()).unwrap();
    assert_eq!(serde_json::to_value(typed).unwrap(), page);
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{page}");
    let item = &items[0];
    assert_eq!(item["decision_id"], json!(decision));
    assert_eq!(
        item["options"],
        json!([
            {"option_id":"restore_branch","label":"Restore branch"},
            {"option_id":"publish_new_branch","label":"Publish new branch"},
            {"option_id":"drop_change","label":"Drop change"},
        ])
    );
    assert!(item["selected_option_id"].is_null());
    assert_eq!(
        item["result"],
        json!({"result_id":c.result_id,"revision":c.revision})
    );
    // The other revision of the same result lists only its own question.
    let (_, other) = call(
        &c.app,
        &format!(
            "/api/questions/decisions?result_id={}&result_revision={}",
            c.result_id,
            "0".repeat(64)
        ),
        None,
    )
    .await;
    let ids: Vec<&Value> = other["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| &i["decision_id"])
        .collect();
    assert_eq!(ids, [&json!(irrelevant)]);
    let (_, all) = call(&c.app, "/api/questions/decisions?state=open", None).await;
    assert_eq!(all["items"].as_array().unwrap().len(), 3);
    let legacy_item = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["decision_id"] == json!(legacy))
        .unwrap();
    for field in ["options", "selected_option_id", "result"] {
        assert!(legacy_item[field].is_null(), "{field}");
    }
    for bad in [
        format!("result_id={}", c.result_id),
        format!("result_revision={}", c.revision),
        format!(
            "result_id={}&result_revision={}",
            c.result_id,
            c.revision.to_uppercase()
        ),
        format!("result_id={}&result_revision=abc", c.result_id),
        format!(
            "result_id=00000000-0000-0000-0000-000000000000&result_revision={}",
            c.revision
        ),
    ] {
        let (status, body) = call(&c.app, &format!("/api/questions/decisions?{bad}"), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
    }
    // A cursor is bound to its result filter.
    sqlx::query(
        "UPDATE question_decisions SET result_id=$2,result_revision=$3 WHERE decision_id=$1",
    )
    .bind(legacy)
    .bind(c.result_id)
    .bind(&c.revision)
    .execute(&c.pool)
    .await
    .unwrap();
    let (_, first) = call(&c.app, &format!("{exact}&limit=1"), None).await;
    let cursor = first["next_cursor"].as_str().unwrap();
    let (status, _) = call(
        &c.app,
        &format!(
            "/api/questions/decisions?state=open&project_id={project}&limit=1&cursor={cursor}"
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::GONE);
    let (status, next) = call(&c.app, &format!("{exact}&limit=1&cursor={cursor}"), None).await;
    assert_eq!(status, StatusCode::OK, "{next}");
    assert_eq!(next["items"][0]["decision_id"], json!(legacy));
    sqlx::query(
        "UPDATE question_decisions SET result_id=NULL,result_revision=NULL WHERE decision_id=$1",
    )
    .bind(legacy)
    .execute(&c.pool)
    .await
    .unwrap();
    let (status, detail) = call(
        &c.app,
        &format!("/api/questions/decisions/{decision}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let _: QuestionInboxDetail = serde_json::from_value(detail.clone()).unwrap();
    assert_eq!(detail["item"], page["items"][0]);
}

/// Refusals record nothing; one choice is confirmed and replays identically.
async fn answers_one_choice(c: &Choice, decision: Uuid) -> Value {
    let refused = [
        json!({"answer":"Publish new branch"}),
        json!({"option_id":"publish_on_friday"}),
        json!({"option_id":"Publish_new_branch"}),
        json!({"answer":"Publish new branch","option_id":"publish_new_branch"}),
        json!({}),
    ];
    for payload in refused {
        let (status, body) = call(
            &c.app,
            "/api/v1/actions",
            Some(action(decision, Uuid::new_v4(), "1", payload.clone())),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{payload}: {body}"
        );
    }
    // The decision revision fence: revision 2 does not exist yet.
    let (status, stale) = call(
        &c.app,
        "/api/v1/actions",
        Some(action(
            decision,
            Uuid::new_v4(),
            "2",
            json!({"option_id":"drop_change"}),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{stale}");
    assert_eq!(stale["data"]["disposition"], "conflict");
    assert_eq!(
        count(
            &c.pool,
            "SELECT count(*) FROM question_decisions WHERE state='answered'"
        )
        .await,
        0
    );
    let operation = Uuid::new_v4();
    let request = action(
        decision,
        operation,
        "1",
        json!({"option_id":"publish_new_branch"}),
    );
    let (status, confirmed) = call(&c.app, "/api/v1/actions", Some(request.clone())).await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    assert_eq!(confirmed["data"]["disposition"], "confirmed");
    assert_eq!(confirmed["data"]["receipt_refs"][0]["revision"], "2");
    let (status, replay) = call(&c.app, "/api/v1/actions", Some(request.clone())).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["data"], confirmed["data"]);
    // The same operation with other bytes is refused by the journal.
    let mut changed = request;
    changed["payload"]["option_id"] = json!("drop_change");
    assert_eq!(
        call(&c.app, "/api/v1/actions", Some(changed)).await.0,
        StatusCode::CONFLICT
    );
    // Another view's later answer, at either revision, changes nothing.
    for revision in ["1", "2"] {
        let (status, late) = call(
            &c.app,
            "/api/v1/actions",
            Some(action(
                decision,
                Uuid::new_v4(),
                revision,
                json!({"option_id":"drop_change"}),
            )),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{late}");
        assert_eq!(late["data"]["disposition"], "conflict", "{revision}");
    }
    let f = &c.env.f;
    let direct = questions::answer_choice(
        &f.state,
        f.actor,
        questions::DecisionRevision::new(decision, 1),
        operation,
        "drop_change",
    )
    .await
    .unwrap_err();
    assert_eq!(direct.0, "id_conflict");
    let replayed = questions::answer_choice(
        &f.state,
        f.actor,
        questions::DecisionRevision::new(decision, 1),
        operation,
        "publish_new_branch",
    )
    .await
    .unwrap();
    assert_eq!(replayed["selected_option_id"], "publish_new_branch");
    replayed
}

async fn legacy_questions_keep_free_text(c: &Choice, legacy: Uuid) {
    let (status, body) = call(
        &c.app,
        "/api/v1/actions",
        Some(action(
            legacy,
            Uuid::new_v4(),
            "1",
            json!({"option_id":"publish_new_branch"}),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = call(
        &c.app,
        "/api/v1/actions",
        Some(action(
            legacy,
            Uuid::new_v4(),
            "1",
            json!({"answer":"Keep it"}),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed");
    let (_, detail) = call(&c.app, &format!("/api/questions/decisions/{legacy}"), None).await;
    assert_eq!(detail["item"]["answer"], "Keep it");
    assert!(detail["item"]["selected_option_id"].is_null());
    assert!(detail["item"]["options"].is_null());
}

/// A fresh read after the answer shows the recorded label, ID and one receipt.
async fn reopens_the_recorded_choice(c: &Choice, decision: Uuid, receipt: &Value) {
    let (status, detail) = call(
        &c.app,
        &format!("/api/questions/decisions/{decision}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let item = &detail["item"];
    assert_eq!(item["state"], "answered");
    assert_eq!(item["decision_revision"], "2");
    assert_eq!(item["answer"], "Publish new branch");
    assert_eq!(item["selected_option_id"], "publish_new_branch");
    assert_eq!(item["delivery"], json!({"kind":"wait"}));
    assert_eq!(item["options"].as_array().unwrap().len(), 3);
    let (_, closed) = call(
        &c.app,
        &format!(
            "/api/questions/decisions?state=closed&result_id={}&result_revision={}",
            c.result_id, c.revision
        ),
        None,
    )
    .await;
    assert_eq!(closed["items"].as_array().unwrap().len(), 1);
    assert_eq!(closed["items"][0], *item);
    let receipts: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT receipt_digest,selected_option_id FROM question_decisions WHERE decision_id=$1",
    )
    .bind(decision)
    .fetch_all(&c.pool)
    .await
    .unwrap();
    assert_eq!(
        receipts,
        [(
            receipt["receipt_digest"].as_str().map(str::to_owned),
            Some("publish_new_branch".to_owned())
        )]
    );
}

async fn resumes_the_waiter_once(c: &Choice, decision: Uuid, wait: Uuid) {
    let f = &c.env.f;
    f.time.store((NOW + 61_000) as i64, Ordering::SeqCst);
    waits::reconcile_due(&f.state, 64).await.unwrap();
    f.time.store((NOW + 125_000) as i64, Ordering::SeqCst);
    waits::reconcile_due(&f.state, 64).await.unwrap();
    let (outcomes, kind): (i64, Option<String>) =
        sqlx::query_as("SELECT count(*),max(kind) FROM agent_wait_outcomes WHERE wait_id=$1")
            .bind(wait)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!((outcomes, kind.as_deref()), (1, Some("satisfied")));
    let intents: Vec<String> =
        sqlx::query_scalar("SELECT state FROM agent_wait_resume_intents WHERE wait_id=$1")
            .bind(wait)
            .fetch_all(&c.pool)
            .await
            .unwrap();
    assert_eq!(intents, ["ready"]);
    let shown = questions::show(
        &f.state,
        f.node.node_id,
        c.env.report.binding.attempt_id,
        decision,
    )
    .await
    .unwrap();
    assert_eq!(shown["state"], "answered");
    assert_eq!(shown["answer"], "Publish new branch");
    assert_eq!(shown["selected_option_id"], "publish_new_branch");
    assert_eq!(shown["options"], json!(delivery_choices()));
    let mail: i64 = sqlx::query_scalar("SELECT count(*) FROM mailbox_messages WHERE thread_id=$1")
        .bind(decision)
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert_eq!(mail, 0);
}

#[tokio::test]
async fn concurrent_choice_answers_record_exactly_one() {
    let c = Choice::new().await;
    let shape = questions::QuestionShape {
        options: Some(delivery_choices()),
        result: None,
    };
    let asked = c.ask(Uuid::new_v4(), &shape).await.unwrap();
    assert!(asked.get("result").is_none());
    let decision: Uuid = asked["decision_id"].as_str().unwrap().parse().unwrap();
    let f = &c.env.f;
    let at = questions::DecisionRevision::new(decision, 1);
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let (a, b) = tokio::join!(
        questions::answer_choice(&f.state, f.actor, at, first, "restore_branch"),
        questions::answer_choice(&f.state, f.actor, at, second, "drop_change"),
    );
    let (winner, loser) = match (&a, &b) {
        (Ok(_), Err(e)) => ((first, "restore_branch", "Restore branch"), (second, e.0)),
        (Err(e), Ok(_)) => ((second, "drop_change", "Drop change"), (first, e.0)),
        _ => panic!("exactly one answer must win: {a:?} {b:?}"),
    };
    assert_eq!(loser.1, "stale_revision");
    let row: (String, String, Uuid, i64) = sqlx::query_as(
        "SELECT answer,selected_option_id,answer_operation_id,decision_revision FROM question_decisions WHERE decision_id=$1",
    )
    .bind(decision)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(row, (winner.2.to_owned(), winner.1.to_owned(), winner.0, 2));
    // The loser's retry is still refused; the winner's replay is idempotent.
    let retry = questions::answer_choice(&f.state, f.actor, at, loser.0, "publish_new_branch")
        .await
        .unwrap_err();
    assert_eq!(retry.0, "stale_revision");
    let replay = questions::answer_choice(&f.state, f.actor, at, winner.0, winner.1)
        .await
        .unwrap();
    assert_eq!(replay["decision_revision"], "2");
    // A text answer never applies to a choice question.
    let text = questions::answer(
        &f.state,
        f.actor,
        questions::DecisionRevision::new(decision, 2),
        questions::Submission::new(Uuid::new_v4(), "Restore branch"),
    )
    .await
    .unwrap_err();
    assert_eq!(text.0, "invalid_request");
}
