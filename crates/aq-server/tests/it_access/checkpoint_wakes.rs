use crate::messaging::{Env, send, setup};
use aq_server::agent_access::{questions, waits};
use aq_supervisor_control::read::inbox::{self, Query};
use aq_wait_engine::wire::Digest;
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use uuid::Uuid;

const AT: i64 = 1_000_000;

struct Boundary {
    env: Env,
    owner: Uuid,
    task: Uuid,
    conversation: Uuid,
    checkpoint: questions::Checkpoint,
    ask_operation: Uuid,
}

impl Boundary {
    async fn new() -> Self {
        let env = setup().await;
        let project = id(&env.binding, "project_id");
        let task = id(&env.binding, "task_id");
        sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,'{\"name\":\"Checkpoint fixture\",\"enabled\":true}',1,'{}')")
            .bind(project)
            .execute(&env.pool)
            .await
            .unwrap();
        let conversation = sqlx::query_scalar(
            "SELECT conversation_id FROM supervisor_conversation_ids WHERE project_id=$1",
        )
        .bind(project)
        .fetch_one(&env.pool)
        .await
        .unwrap();
        let owner = sqlx::query_scalar("SELECT id FROM users WHERE role='owner'")
            .fetch_one(&env.pool)
            .await
            .unwrap();
        let report = Uuid::new_v4();
        let revision = Digest::of(b"synthetic reviewed report").as_str().to_owned();
        let mut tx = env.pool.begin().await.unwrap();
        // Seed the retained revision without running the upstream result workflow.
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO result_revision_pins(report_id,result_id,report_revision,project_id,task_id,submitted_at_ms,capture_policy) VALUES($1,$1,$2,$3,$4,$5,'{}')")
            .bind(report)
            .bind(&revision)
            .bind(project)
            .bind(task)
            .bind(AT)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        Self {
            env,
            owner,
            task,
            conversation,
            checkpoint: questions::Checkpoint {
                result_id: report,
                revision,
                signoff: questions::Signoff::Explicit,
            },
            ask_operation: Uuid::new_v4(),
        }
    }

    async fn ask(&self) -> Value {
        questions::ask_checkpoint(
            &self.env.state,
            id(&self.env.binding, "node_id"),
            id(&self.env.binding, "attempt_id"),
            questions::Submission::new(self.ask_operation, "Review this result?"),
            Some(&self.checkpoint),
        )
        .await
        .unwrap()
    }

    async fn inbox(&self) -> Vec<Value> {
        let mut tx = self.env.pool.begin().await.unwrap();
        inbox::page(
            &mut tx,
            Query {
                conversation: self.conversation,
                owner_after: 0,
                inbox_after: 0,
                thread: None,
                limit: 10,
                unread_only: true,
            },
        )
        .await
        .unwrap()
        .messages
    }
}

fn id(value: &Value, field: &str) -> Uuid {
    value[field].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn rollback_leaves_no_wake_and_commit_without_notify_wakes_the_inbox_and_wait() {
    let b = Boundary::new().await;
    let asked = b.ask().await;
    let decision = id(&asked, "decision_id");
    let wait = id(&asked, "wait_id");
    // Simulate a pending checkpoint saved before typed choices were installed.
    sqlx::query("UPDATE question_decisions SET options=NULL WHERE decision_id=$1")
        .bind(decision)
        .execute(&b.env.pool)
        .await
        .unwrap();
    let legacy = b.ask().await;
    assert_eq!(id(&legacy, "decision_id"), decision);
    assert!(legacy.get("options").is_none());
    let target = questions::DecisionRevision::new(decision, 1);
    let answer = questions::Submission::new(Uuid::new_v4(), "Please revise the header.");
    let state = &b.env.state;
    let mut tx = b.env.pool.begin().await.unwrap();
    let (receipt, recorded) = questions::answer_in(state, &mut tx, b.owner, target, answer)
        .await
        .unwrap();
    assert!(recorded.is_some());
    assert!(b.inbox().await.is_empty());
    tx.rollback().await.unwrap();
    assert_eq!(b.ask().await["state"], "pending");
    assert!(b.inbox().await.is_empty());

    let mut tx = b.env.pool.begin().await.unwrap();
    let (committed, recorded) = questions::answer_in(state, &mut tx, b.owner, target, answer)
        .await
        .unwrap();
    assert_eq!(committed, receipt);
    assert_eq!(committed["delivery"]["kind"], "wait");
    assert!(recorded.is_some());
    tx.commit().await.unwrap();
    // Poll the project inbox from a fresh transaction without calling notify.
    let messages = b.inbox().await;
    assert_eq!(messages.len(), 1);
    let body = messages[0]["body"].as_str().unwrap();
    assert!(body.contains(&format!(
        "task {}, decision {decision}, revision 2.",
        b.task
    )));
    assert!(body.contains(&b.checkpoint.revision));
    assert!(body.contains("Checkpoint action: unclassified."));
    let wake_operation = Uuid::new_v5(
        &decision,
        format!("checkpoint-answer-wake:{}:2", b.task).as_bytes(),
    );
    let message: Value =
        sqlx::query_scalar("SELECT response FROM mailbox_operations WHERE operation_id=$1")
            .bind(wake_operation)
            .fetch_one(&b.env.pool)
            .await
            .unwrap();
    assert_eq!(message["message_id"], messages[0]["message_id"]);

    assert_eq!(
        questions::answer(state, b.owner, target, answer)
            .await
            .unwrap(),
        committed
    );
    let duplicate = questions::Submission::new(Uuid::new_v4(), answer.text);
    assert_eq!(
        questions::answer(state, b.owner, target, duplicate)
            .await
            .unwrap_err()
            .0,
        "stale_revision"
    );
    assert_eq!(b.inbox().await, messages);
    for elapsed in [61_000, 125_000] {
        b.env.time.store(AT + elapsed, Ordering::SeqCst);
        waits::reconcile_due(state, 64).await.unwrap();
    }
    let outcomes: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM agent_wait_outcomes WHERE wait_id=$1")
            .bind(wait)
            .fetch_all(&b.env.pool)
            .await
            .unwrap();
    assert_eq!(outcomes, ["satisfied"]);
}

#[tokio::test]
async fn new_checkpoint_wakes_distinguish_requested_changes_from_approval() {
    for action in ["approve", "request_changes"] {
        let b = Boundary::new().await;
        let asked = b.ask().await;
        assert_eq!(b.ask().await, asked);
        assert_eq!(
            asked["checkpoint"]["result_id"],
            json!(b.checkpoint.result_id)
        );
        assert_eq!(asked["checkpoint"]["revision"], b.checkpoint.revision);
        assert_eq!(
            asked["options"],
            json!([
                {"option_id":"approve","label":"Approve","checkpoint_action":"approve"},
                {"option_id":"request_changes","label":"Request changes","checkpoint_action":"request_changes"}
            ])
        );
        let decision = questions::DecisionRevision::new(id(&asked, "decision_id"), 1);
        let receipt =
            questions::answer_choice(&b.env.state, b.owner, decision, Uuid::new_v4(), action)
                .await
                .unwrap();
        assert_eq!(receipt["selected_option_id"], action);
        let messages = b.inbox().await;
        assert_eq!(messages.len(), 1);
        let body = messages[0]["body"].as_str().unwrap();
        assert!(body.contains(&format!("Checkpoint action: {action}.")));
        assert!(body.contains(&b.checkpoint.revision));
    }
}

#[tokio::test]
async fn escalated_checkpoint_answers_share_one_inbox_wake() {
    let b = Boundary::new().await;
    let asked = b.ask().await;
    let decision = id(&asked, "decision_id");
    sqlx::query(
        "INSERT INTO owner_decision_escalations(decision_id,revision,subject_kind,project_id,task_id,choices,content,created_at_ms)
         SELECT decision_id,decision_revision,'question',project_id,task_id,$2,question,created_at_ms
         FROM question_decisions WHERE decision_id=$1",
    )
    .bind(decision)
    .bind(json!(["Approve", "Request changes"]))
    .execute(&b.env.pool)
    .await
    .unwrap();
    let path = format!(
        "/api/human/conversations/{}/decisions/{decision}/reply",
        b.conversation
    );
    let reply =
        json!({"operation_id":Uuid::new_v4(),"expected_revision":1,"text":"Request changes"});
    let (status, receipt) = send(&b.env.admin, &path, None, Some(reply.clone())).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["disposition"], "answered");
    assert_eq!(
        send(&b.env.admin, &path, None, Some(reply)).await,
        (status, receipt)
    );
    let messages = b.inbox().await;
    assert_eq!(messages.len(), 1);
    assert!(
        messages[0]["body"]
            .as_str()
            .unwrap()
            .contains("Checkpoint action: request_changes.")
    );
}
