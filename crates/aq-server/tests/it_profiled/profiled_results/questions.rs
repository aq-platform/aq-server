//! F5 agent questions: a typed `question` decision wakes the waiting attempt
//! once through H4, or reaches an ended attempt's continuation as task mail.
use super::*;
use aq_server::agent_access::{questions, waits};
use serde_json::Value;

struct Asked {
    env: ReviewEnv,
    decision_id: Uuid,
    wait_id: Uuid,
}
impl Asked {
    fn node(&self) -> Uuid {
        self.env.f.node.node_id
    }
    fn attempt(&self) -> Uuid {
        self.env.report.binding.attempt_id
    }
}
async fn ask(env: ReviewEnv, operation: Uuid) -> (Asked, serde_json::Value) {
    let asked = questions::ask(
        &env.f.state,
        env.f.node.node_id,
        env.report.binding.attempt_id,
        questions::Submission::new(operation, "Which database should the migration target?"),
    )
    .await
    .unwrap();
    let id = |k: &str| Uuid::parse_str(asked[k].as_str().unwrap()).unwrap();
    (
        Asked {
            decision_id: id("decision_id"),
            wait_id: id("wait_id"),
            env,
        },
        asked,
    )
}

#[tokio::test]
async fn question_answer_resumes_waiting_attempt() {
    let env = Box::pin(review_env(1)).await;
    let operation = Uuid::new_v4();
    let (q, asked) = ask(env, operation).await;

    let pool = q.env.f.db.pool().await;
    verify_question_replay(&q, operation, asked, &pool).await;
    verify_answer_replay(&q).await;
    verify_wait_wakes_once(&q, &pool).await;
}
async fn verify_question_replay(
    q: &Asked,
    operation: Uuid,
    asked: serde_json::Value,
    pool: &sqlx::PgPool,
) {
    let f = &q.env.f;
    assert_eq!(asked["kind"], "question");
    assert_eq!(asked["state"], "pending");
    assert_eq!(asked["decision_revision"], "1");
    assert_eq!(asked["subject_id"], json!(f.selection.lineage.task_id));

    // Replay returns the same decision; a changed question under the same
    // operation is a conflict and creates nothing.
    let replay = questions::ask(
        &f.state,
        q.node(),
        q.attempt(),
        questions::Submission::new(operation, "Which database should the migration target?"),
    )
    .await
    .unwrap();
    assert_eq!(replay, asked);
    let changed = questions::ask(
        &f.state,
        q.node(),
        q.attempt(),
        questions::Submission::new(operation, "Something else?"),
    )
    .await
    .unwrap_err();
    assert_eq!(changed.0, "id_conflict");
    let decisions: i64 = sqlx::query_scalar("SELECT count(*) FROM question_decisions")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(decisions, 1);
    let phase: String = sqlx::query_scalar("SELECT phase FROM agent_waits WHERE wait_id=$1")
        .bind(q.wait_id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(phase, "pending");
}
async fn verify_answer_replay(q: &Asked) {
    let f = &q.env.f;
    // A stale revision changes nothing; the exact revision answers once.
    let answer = Uuid::new_v4();
    let stale = questions::answer(
        &f.state,
        f.actor,
        questions::DecisionRevision::new(q.decision_id, 2),
        questions::Submission::new(answer, "Postgres"),
    )
    .await
    .unwrap_err();
    assert_eq!(stale.0, "stale_revision");
    let receipt = questions::answer(
        &f.state,
        f.actor,
        questions::DecisionRevision::new(q.decision_id, 1),
        questions::Submission::new(answer, "Postgres"),
    )
    .await
    .unwrap();
    assert_eq!(receipt["decision_revision"], "2");
    assert_eq!(receipt["delivery"], json!({"kind":"wait"}));
    let again = questions::answer(
        &f.state,
        f.actor,
        questions::DecisionRevision::new(q.decision_id, 1),
        questions::Submission::new(answer, "Postgres"),
    )
    .await
    .unwrap();
    assert_eq!(again, receipt);
    let second = questions::answer(
        &f.state,
        f.actor,
        questions::DecisionRevision::new(q.decision_id, 2),
        questions::Submission::new(Uuid::new_v4(), "SQLite"),
    )
    .await
    .unwrap_err();
    // Another answer won: the question is no longer at that revision.
    assert_eq!(second.0, "stale_revision");
    let changed = questions::answer(
        &f.state,
        f.actor,
        questions::DecisionRevision::new(q.decision_id, 1),
        questions::Submission::new(answer, "SQLite"),
    )
    .await
    .unwrap_err();
    assert_eq!(changed.0, "id_conflict");
}
async fn verify_wait_wakes_once(q: &Asked, pool: &sqlx::PgPool) {
    let f = &q.env.f;
    // Duplicate reconciliation records exactly one outcome and one intent.
    f.time.store((NOW + 61_000) as i64, Ordering::SeqCst);
    waits::reconcile_due(&f.state, 64).await.unwrap();
    f.time.store((NOW + 125_000) as i64, Ordering::SeqCst);
    waits::reconcile_due(&f.state, 64).await.unwrap();
    let (outcomes, kind): (i64, Option<String>) =
        sqlx::query_as("SELECT count(*),max(kind) FROM agent_wait_outcomes WHERE wait_id=$1")
            .bind(q.wait_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!((outcomes, kind.as_deref()), (1, Some("satisfied")));
    let intents: Vec<String> =
        sqlx::query_scalar("SELECT state FROM agent_wait_resume_intents WHERE wait_id=$1")
            .bind(q.wait_id)
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(intents, ["ready"]);

    let shown = questions::show(&f.state, q.node(), q.attempt(), q.decision_id)
        .await
        .unwrap();
    assert_eq!(shown["state"], "answered");
    assert_eq!(shown["answer"], "Postgres");
    // A live waiting attempt is woken by the wait, never by mail.
    let mail: i64 = sqlx::query_scalar("SELECT count(*) FROM mailbox_messages WHERE thread_id=$1")
        .bind(q.decision_id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(mail, 0);
}

#[tokio::test]
async fn question_after_attempt_ended_routes_to_continuation() {
    let env = Box::pin(review_env(1)).await;
    let (q, _) = ask(env, Uuid::new_v4()).await;
    let f = &q.env.f;
    let pool = f.db.pool().await;
    // The asking attempt ends: its launch binding is revoked.
    let l = &f.selection.lineage;
    sqlx::query("INSERT INTO agent_launch_bindings(attempt_id,node_id,binding,profile,context,revoked) VALUES($1,$2,$3,'{}','{}',TRUE)")
        .bind(q.attempt())
        .bind(q.node())
        .bind(json!({"task_id":l.task_id,"project_id":l.project_id,"workspace_id":l.workspace_id,"attempt_id":q.attempt(),"session_id":Uuid::new_v4(),"generation":1}))
        .execute(&pool)
        .await
        .unwrap();

    let receipt = questions::answer(
        &f.state,
        f.actor,
        questions::DecisionRevision::new(q.decision_id, 1),
        questions::Submission::new(Uuid::new_v4(), "Use Postgres 17"),
    )
    .await
    .unwrap();
    assert_eq!(receipt["delivery"]["kind"], "task_mail");
    let rows = sqlx::query(
        "SELECT message_id,recipient,sender,body FROM mailbox_messages WHERE thread_id=$1",
    )
    .bind(q.decision_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    let recipient: serde_json::Value = sqlx::Row::get(&rows[0], "recipient");
    let sender: serde_json::Value = sqlx::Row::get(&rows[0], "sender");
    let body: String = sqlx::Row::get(&rows[0], "body");
    assert_eq!(recipient["kind"], "task");
    assert_eq!(recipient["task_id"], json!(l.task_id));
    assert_eq!(sender["component"], "question_answer");
    assert!(body.contains("Use Postgres 17"));
    assert_eq!(
        json!(sqlx::Row::get::<Uuid, _>(&rows[0], "message_id")),
        receipt["delivery"]["message_id"]
    );
    // No session-addressed mail was created or retargeted.
    let session_mail: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mailbox_messages WHERE recipient->>'kind'='session'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(session_mail, 0);
}

/// Registered owner commands against a disposable fixture principal only.
#[tokio::test]
async fn registered_suspend_then_answer_preserves_pending_approval_and_result() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let w = Box::pin(super::waits::wait_env()).await;
    let approval = w.decision_id;
    let (q, _) = ask(w.env, Uuid::new_v4()).await;
    let f = &q.env.f;
    let pool = f.db.pool().await;
    let result_before: Value =
        sqlx::query_scalar("SELECT to_jsonb(r) FROM profiled_result_reports r WHERE report_id=$1")
            .bind(q.env.report.report_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let approval_before: Value = sqlx::query_scalar(
        "SELECT to_jsonb(d) FROM human_decision_requests d WHERE decision_id=$1",
    )
    .bind(approval)
    .fetch_one(&pool)
    .await
    .unwrap();
    let app = aq_server::build_admin_router(f.state.clone());
    async fn command(app: &axum::Router, name: &str, body: Value) -> (StatusCode, Value) {
        let response = app
            .clone()
            .oneshot(
                Request::post(format!("/api/v1/commands/{name}"))
                    .header("x-aq-dev-email", "owner@localhost")
                    .header("x-aq-request", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
    let suspend = json!({"params":{"wait_id":q.wait_id}});
    let (status, directive) = command(&app, "wait.suspend", suspend.clone()).await;
    assert_eq!(status, StatusCode::OK, "{directive}");
    assert_eq!(
        command(&app, "wait.suspend", suspend).await,
        (status, directive)
    );
    let question = questions::show(&f.state, q.node(), q.attempt(), q.decision_id)
        .await
        .unwrap();
    assert_eq!(question["state"], "pending");
    let operation = Uuid::new_v4();
    let answer = json!({"operation_id":operation,"params":{"operation_id":operation,"decision_id":q.decision_id,"expected_revision":"1","answer":"Use the disposable test database"}});
    let (status, response) = command(&app, "question.answer", answer.clone()).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let (again, _) = command(&app, "question.answer", answer).await;
    assert_eq!(again, StatusCode::OK);
    let question = questions::show(&f.state, q.node(), q.attempt(), q.decision_id)
        .await
        .unwrap();
    assert_eq!(question["state"], "answered");
    assert_eq!(question["decision_id"], json!(q.decision_id));
    assert_eq!(question["answer"], "Use the disposable test database");
    let result_after: Value =
        sqlx::query_scalar("SELECT to_jsonb(r) FROM profiled_result_reports r WHERE report_id=$1")
            .bind(q.env.report.report_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let approval_after: Value = sqlx::query_scalar(
        "SELECT to_jsonb(d) FROM human_decision_requests d WHERE decision_id=$1",
    )
    .bind(approval)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(result_before, result_after);
    assert_eq!(approval_before, approval_after);
    let attempts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(f.selection.lineage.task_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        attempts, 1,
        "commands must not manufacture replacement authority"
    );
}
