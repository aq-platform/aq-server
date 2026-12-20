//! Task 562a70cc: a checkpoint question bound to the reviewed result revision
//! is approved by the supervisor from the owner's real Results comment, with
//! the server checking origin, revision, freshness and the pending decision.
use super::*;
use aq_server::{
    agent_access::{questions, waits},
    checkpoint_feedback::{self as checkpoint, Actor, Decision, Outcome},
};
use aq_supervisor_control::read::DelegatedSupervisor;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::Value;
use tower::ServiceExt;

const QUESTION: &str = "Checkpoint 3: please review the Results revision. May I continue?";

struct Env {
    env: ReviewEnv,
    app: Router,
    pool: sqlx::PgPool,
    result: Uuid,
    revision: String,
}
impl Env {
    fn f(&self) -> &Fixture {
        &self.env.f
    }
    fn node(&self) -> Uuid {
        self.env.f.node.node_id
    }
    fn attempt(&self) -> Uuid {
        self.env.report.binding.attempt_id
    }
    fn report(&self) -> Uuid {
        self.env.report.report_id
    }
    fn project(&self) -> Uuid {
        self.env.f.selection.lineage.project_id
    }
    fn supervisor(&self) -> Actor {
        Actor {
            user: self.env.f.actor,
            supervisor: Some(DelegatedSupervisor {
                actor_id: Uuid::from_u128(0x5e),
                project_id: Some(self.project()),
            }),
        }
    }
}

async fn env() -> Env {
    let env = Box::pin(review_env(1)).await;
    let pool = env.f.db.pool().await;
    let (result, revision): (Uuid, String) = sqlx::query_as(
        "SELECT result_id,report_revision FROM result_revision_pins WHERE report_id=$1",
    )
    .bind(env.report.report_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let app = aq_server::build_admin_router(env.f.state.clone());
    Env {
        env,
        app,
        pool,
        result,
        revision,
    }
}

/// How a comment request is authenticated: the owner's browser session, or
/// an owner-mode client with the same owner identity.
#[derive(Clone, Copy)]
enum Via {
    Browser,
    OwnerClient,
}
async fn send(
    app: &Router,
    method: &str,
    path: &str,
    via: Via,
    body: Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("x-aq-dev-email", "owner@localhost")
        .header("x-aq-request", "1")
        .header("content-type", "application/json");
    if matches!(via, Via::Browser) {
        request = request
            .header("sec-fetch-site", "same-origin")
            .header("sec-fetch-mode", "cors");
    }
    let body = if body.is_null() {
        Body::empty()
    } else {
        Body::from(body.to_string())
    };
    let response = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"text":String::from_utf8_lossy(&bytes)})),
    )
}

async fn ask(e: &Env, signoff: questions::Signoff) -> (Uuid, Uuid, Value) {
    let asked = questions::ask_checkpoint(
        &e.f().state,
        e.node(),
        e.attempt(),
        questions::Submission::new(Uuid::new_v4(), QUESTION),
        Some(&questions::Checkpoint {
            result_id: e.report(),
            revision: e.revision.clone(),
            signoff,
        }),
    )
    .await
    .unwrap();
    let id = |k: &str| Uuid::parse_str(asked[k].as_str().unwrap()).unwrap();
    (id("decision_id"), id("wait_id"), asked)
}

async fn ask_legacy(e: &Env, signoff: questions::Signoff) -> (Uuid, Uuid, Value) {
    let (decision, wait, asked) = ask(e, signoff).await;
    sqlx::query("UPDATE question_decisions SET options=NULL WHERE decision_id=$1")
        .bind(decision)
        .execute(&e.pool)
        .await
        .unwrap();
    (decision, wait, asked)
}

/// Comment on `report` at `revision` (the checkpoint's by default).
async fn comment_on(e: &Env, (report, revision): (Uuid, &str), via: Via, body: &str) -> Uuid {
    let version: i64 = sqlx::query_scalar(
        "SELECT a.version FROM result_aggregates a JOIN result_revision_pins p USING(result_id) WHERE p.report_id=$1",
    )
    .bind(report)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    let id = Uuid::new_v4();
    let request = json!({"operation_id":id,"expected_version":version.to_string(),"body":body,"anchor":{"kind":"result"},"follow":false});
    let path = format!("/api/v1/results/{report}/revisions/{revision}/comments");
    let (status, out) = send(&e.app, "POST", &path, via, request).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["disposition"], "confirmed", "{out}");
    id
}
async fn comment(e: &Env, via: Via, body: &str) -> Uuid {
    comment_on(e, (e.report(), &e.revision.clone()), via, body).await
}

fn req(decision_id: Uuid, comment_id: Uuid, outcome: Outcome) -> Decision<'static> {
    Decision {
        operation_id: Uuid::new_v4(),
        decision_id,
        expected_revision: 1,
        comment_id,
        comment_revision: 1,
        outcome,
        message: None,
    }
}

/// The supervisor notices delivered for `decision`, oldest first.
async fn notices(e: &Env, decision: Uuid) -> Vec<String> {
    sqlx::query_scalar("SELECT m.body FROM checkpoint_feedback_deliveries f JOIN mailbox_messages m USING(message_id) WHERE f.decision_id=$1 ORDER BY f.queued_at_ms,f.comment_id")
        .bind(decision)
        .fetch_all(&e.pool)
        .await
        .unwrap()
}
async fn delivery_states(e: &Env, decision: Uuid) -> Vec<String> {
    sqlx::query_scalar("SELECT state FROM checkpoint_feedback_deliveries WHERE decision_id=$1 ORDER BY queued_at_ms,comment_id,comment_revision")
        .bind(decision)
        .fetch_all(&e.pool)
        .await
        .unwrap()
}
async fn question_state(e: &Env, decision: Uuid) -> Value {
    questions::show(&e.f().state, e.node(), e.attempt(), decision)
        .await
        .unwrap()
}
fn action(kind: &str, decision: Uuid, revision: &str, payload: Value) -> Value {
    let operation = payload["operation_id"].clone();
    json!({"kind":kind,"operation_id":operation,"subject":{"type":"decision","id":decision,"revision":revision},"expected_versions":{"decision":revision},"payload":payload})
}

#[tokio::test]
async fn owner_comment_approves_the_checkpoint_and_releases_the_wait_without_another_owner_action()
{
    let e = env().await;
    let (decision, wait, asked) = ask(&e, questions::Signoff::Comment).await;
    // The binding is explicit at creation and visible to the agent and the dashboard.
    assert_eq!(asked["checkpoint"]["result_id"], json!(e.result));
    assert_eq!(asked["checkpoint"]["report_id"], json!(e.report()));
    assert_eq!(asked["checkpoint"]["revision"], json!(e.revision));
    assert_eq!(asked["checkpoint"]["signoff"], "comment");
    let detail = format!("/api/questions/decisions/{decision}");
    let (status, shown) = send(&e.app, "GET", &detail, Via::Browser, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["item"]["checkpoint"]["result_id"], json!(e.result));
    assert_eq!(shown["item"]["checkpoint"]["revision"], json!(e.revision));
    assert_eq!(shown["item"]["checkpoint"]["comment_answer"], Value::Null);

    // The owner reviews the exact revision and says so in a Results comment.
    let said = comment(&e, Via::Browser, "Looks good to me!").await;
    let origin: String = sqlx::query_scalar(
        "SELECT origin FROM result_comment_origins WHERE comment_id=$1 AND revision=1",
    )
    .bind(said)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(origin, "human_session");
    // Delivered durably, once, to the project supervisor with what it needs.
    assert_eq!(delivery_states(&e, decision).await, ["delivered"]);
    let notice = &notices(&e, decision).await[0];
    for part in [
        decision.to_string(),
        said.to_string(),
        e.revision.clone(),
        "Looks good to me!".into(),
        "AQ reads this comment as: approves".into(),
        "aq question comment-decide".into(),
    ] {
        assert!(notice.contains(&part), "{part} missing from {notice}");
    }
    // A duplicate delivery pass sends nothing more.
    assert_eq!(
        checkpoint::deliver_pending(&e.f().state, 64).await.unwrap(),
        0
    );
    assert_eq!(notices(&e, decision).await.len(), 1);

    // The supervisor records the approval from the immutable comment revision.
    let approve = req(decision, said, Outcome::Approve);
    let receipt = checkpoint::decide(&e.f().state, e.supervisor(), approve)
        .await
        .unwrap();
    assert_eq!(receipt["outcome"], "approved");
    assert_eq!(receipt["decision_revision"], "2");
    assert_eq!(
        checkpoint::decide(&e.f().state, e.supervisor(), approve)
            .await
            .unwrap(),
        receipt,
        "a retried operation returns its first receipt"
    );
    let task = e.f().selection.lineage.task_id;
    let prefix =
        format!("Checkpoint answer recorded for task {task}, decision {decision}, revision 2.");
    let wakes: Vec<String> =
        sqlx::query_scalar("SELECT body FROM mailbox_messages WHERE starts_with(body, $1)")
            .bind(&prefix)
            .fetch_all(&e.pool)
            .await
            .unwrap();
    assert_eq!(
        wakes.len(),
        1,
        "replaying the approval leaves one supervisor wake"
    );
    assert!(wakes[0].contains(&format!(
        "Reviewed report {}, revision {}",
        e.report(),
        e.revision
    )));
    // Who said what, on which revision, who acted and the outcome are retained.
    let (author, acting, supervisor, report, revision): (Uuid, Uuid, Option<Uuid>, Uuid, String) =
        sqlx::query_as("SELECT author_id,acting_user_id,supervisor_actor_id,report_id,report_revision FROM checkpoint_comment_outcomes WHERE decision_id=$1")
            .bind(decision)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(
        (author, acting, supervisor, report, revision),
        (
            e.f().actor,
            e.f().actor,
            Some(Uuid::from_u128(0x5e)),
            e.report(),
            e.revision.clone()
        )
    );
    let answered = question_state(&e, decision).await;
    assert_eq!(answered["state"], "answered");
    assert_eq!(answered["selected_option_id"], "approve");
    assert_eq!(answered["answer"], "Approve");
    assert!(wakes[0].contains("Checkpoint action: approve."));
    assert_eq!(
        answered["checkpoint"]["comment_answer"]["outcome"],
        "approved"
    );

    // Normal downstream release: the waiting attempt's wait is satisfied once.
    let f = e.f();
    f.time.store((NOW + 61_000) as i64, Ordering::SeqCst);
    waits::reconcile_due(&f.state, 64).await.unwrap();
    f.time.store((NOW + 125_000) as i64, Ordering::SeqCst);
    waits::reconcile_due(&f.state, 64).await.unwrap();
    let (outcomes, kind): (i64, Option<String>) =
        sqlx::query_as("SELECT count(*),max(kind) FROM agent_wait_outcomes WHERE wait_id=$1")
            .bind(wait)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!((outcomes, kind.as_deref()), (1, Some("satisfied")));
    let intents: Vec<String> =
        sqlx::query_scalar("SELECT state FROM agent_wait_resume_intents WHERE wait_id=$1")
            .bind(wait)
            .fetch_all(&e.pool)
            .await
            .unwrap();
    assert_eq!(intents, ["ready"]);

    // The dashboard shows the link and the comment answer; a later button
    // answer is deduplicated against it.
    let (_, shown) = send(&e.app, "GET", &detail, Via::Browser, Value::Null).await;
    let answer = &shown["item"]["checkpoint"]["comment_answer"];
    assert_eq!(answer["outcome"], "approved", "{shown}");
    assert_eq!(answer["comment_id"], json!(said));
    assert_eq!(answer["comment_revision"], "1");
    assert_eq!(answer["supervisor_actor_id"], json!(Uuid::from_u128(0x5e)));
    let op = Uuid::new_v4();
    let button = action(
        "question.answer",
        decision,
        "1",
        json!({"operation_id":op,"expected_revision":"1","option_id":"approve"}),
    );
    let (_, out) = send(&e.app, "POST", "/api/v1/actions", Via::Browser, button).await;
    assert_eq!(out["data"]["disposition"], "conflict", "{out}");
    assert_eq!(
        question_state(&e, decision).await["answer"],
        answered["answer"]
    );
}

#[tokio::test]
async fn comment_decisions_check_origin_revision_freshness_and_intent() {
    let e = env().await;
    // Feedback written before the checkpoint existed is not fresh.
    let early = comment(&e, Via::Browser, "LGTM").await;
    e.f().time.store((NOW + 1_000) as i64, Ordering::SeqCst);
    let (decision, _, _) = ask_legacy(&e, questions::Signoff::Comment).await;
    let state = &e.f().state;
    let supervisor = e.supervisor();
    let refused = |d| async move {
        checkpoint::decide(state, supervisor, d)
            .await
            .unwrap_err()
            .0
    };
    assert_eq!(
        refused(req(decision, early, Outcome::Approve)).await,
        "comment_predates_checkpoint"
    );
    assert!(delivery_states(&e, decision).await.is_empty());

    // Owner-mode automation shares the owner's author_id but is not a human.
    let client = comment(&e, Via::OwnerClient, "Looks good to me!").await;
    assert!(
        delivery_states(&e, decision).await.is_empty(),
        "nothing queued"
    );
    assert_eq!(
        refused(req(decision, client, Outcome::Approve)).await,
        "not_human_origin"
    );
    // A supervisor comment written through the owner bridge (author_id is the owner's).
    let bridged = Uuid::new_v4();
    let thread: Uuid = sqlx::query_scalar("SELECT thread_id FROM result_comments WHERE id=$1")
        .bind(client)
        .fetch_one(&e.pool)
        .await
        .unwrap();
    let at = (NOW + 2_000) as i64;
    sqlx::query("INSERT INTO result_comments(id,thread_id,created_at_ms) VALUES($1,$2,$3)")
        .bind(bridged)
        .bind(thread)
        .bind(at)
        .execute(&e.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO result_comment_revisions VALUES($1,1,$2,'Looks good to me!',$3)")
        .bind(bridged)
        .bind(e.f().actor)
        .bind(at)
        .execute(&e.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO result_comment_origins(comment_id,revision,origin,supervisor_actor_id) VALUES($1,1,'supervisor',$2)")
        .bind(bridged)
        .bind(Uuid::from_u128(0x5e))
        .execute(&e.pool)
        .await
        .unwrap();
    assert_eq!(
        refused(req(decision, bridged, Outcome::Approve)).await,
        "not_human_origin"
    );

    // Another (newer) result revision is not the reviewed one.
    let mut newer = e.env.report.clone();
    newer.report_id = Uuid::new_v4();
    newer.operation_id = Uuid::new_v4();
    newer.supersedes = Some(e.report());
    let recorded = results::record(state, &context(e.f()).await, &newer)
        .await
        .unwrap();
    let other = comment_on(
        &e,
        (newer.report_id, recorded.report_digest.as_str()),
        Via::Browser,
        "Looks good to me!",
    )
    .await;
    assert!(delivery_states(&e, decision).await.is_empty());
    assert_eq!(
        refused(req(decision, other, Outcome::Approve)).await,
        "wrong_result_revision"
    );

    // Qualified approval is not approval: the supervisor asks one question.
    let qualified = comment(&e, Via::Browser, "Looks good, but the header is misaligned").await;
    assert_eq!(delivery_states(&e, decision).await, ["delivered"]);
    assert!(notices(&e, decision).await[0].contains("AQ reads this comment as: qualified"));
    assert_eq!(
        refused(req(decision, qualified, Outcome::Approve)).await,
        "not_an_unambiguous_approval"
    );
    let mut clarify = req(decision, qualified, Outcome::Clarify);
    clarify.message = Some("Should I fix the header before you approve this checkpoint?");
    let receipt = checkpoint::decide(state, e.supervisor(), clarify)
        .await
        .unwrap();
    assert_eq!(receipt["outcome"], "clarification_requested");
    assert_eq!(receipt["decision_revision"], "1");
    let reply = Uuid::parse_str(receipt["reply_comment_id"].as_str().unwrap()).unwrap();
    let (body, origin): (String, String) = sqlx::query_as("SELECT r.body,o.origin FROM result_comment_revisions r JOIN result_comment_origins o USING(comment_id,revision) WHERE r.comment_id=$1")
        .bind(reply)
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(body, clarify.message.unwrap());
    assert_eq!(origin, "supervisor", "the reply is never a human comment");
    assert_eq!(question_state(&e, decision).await["state"], "pending");

    // Through the scoped action: a refusal names its reason, a stale decision
    // revision is a conflict, and another project's supervisor is refused.
    let op = Uuid::new_v4();
    let request = action(
        "question.comment_decide",
        decision,
        "1",
        json!({"operation_id":op,"expected_revision":"1","comment_id":client,"comment_revision":"1","outcome":"approve"}),
    );
    let (status, out) = send(&e.app, "POST", "/api/v1/actions", Via::Browser, request).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["disposition"], "rejected", "{out}");
    assert_eq!(out["data"]["reason"], "not_human_origin", "{out}");
    let mut stale = req(decision, qualified, Outcome::Approve);
    stale.expected_revision = 2;
    assert_eq!(refused(stale).await, "stale_revision");
    let foreign = Actor {
        supervisor: Some(DelegatedSupervisor {
            actor_id: Uuid::from_u128(0x5f),
            project_id: Some(Uuid::new_v4()),
        }),
        ..e.supervisor()
    };
    let error = checkpoint::decide(state, foreign, req(decision, qualified, Outcome::Clarify))
        .await
        .unwrap_err();
    assert_eq!(
        error.0, "invalid_request",
        "clarify needs its question first"
    );
    let mut foreign_clarify = req(decision, qualified, Outcome::Clarify);
    foreign_clarify.message = Some("?");
    assert_eq!(
        checkpoint::decide(state, foreign, foreign_clarify)
            .await
            .unwrap_err()
            .0,
        "scope_denied"
    );

    // An edited comment: only its current revision decides, and the owner's
    // clarified answer (a change request) is told apart from approval.
    let corrected = format!("/api/v1/comments/{qualified}/revisions");
    let fix = json!({"operation_id":Uuid::new_v4(),"expected_version":"1","body":"Please fix the header first."});
    let (status, out) = send(&e.app, "POST", &corrected, Via::Browser, fix).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(
        delivery_states(&e, decision).await,
        ["delivered", "delivered"]
    );
    let mut old = req(decision, qualified, Outcome::ChangesRequested);
    assert_eq!(refused(old).await, "stale_comment");
    old.comment_revision = 2;
    let mut approve_changes = old;
    approve_changes.outcome = Outcome::Approve;
    assert_eq!(
        refused(approve_changes).await,
        "not_an_unambiguous_approval"
    );
    let receipt = checkpoint::decide(state, e.supervisor(), old)
        .await
        .unwrap();
    assert_eq!(receipt["outcome"], "changes_requested");
    let answered = question_state(&e, decision).await;
    assert_eq!(answered["state"], "answered");
    let answer = answered["answer"].as_str().unwrap();
    assert!(
        answer.starts_with("The owner requested changes"),
        "{answer}"
    );
    assert!(answer.contains("Please fix the header first."), "{answer}");
    let wake: String = sqlx::query_scalar(
        "SELECT body FROM mailbox_messages WHERE starts_with(body, 'Checkpoint answer recorded')",
    )
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert!(wake.contains("Checkpoint action: request_changes."));
    assert_eq!(
        answered["checkpoint"]["comment_answer"]["outcome"],
        "changes_requested"
    );
    let approvals: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM checkpoint_comment_outcomes WHERE decision_id=$1 AND outcome='approved'",
    )
    .bind(decision)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(approvals, 0);
}

#[tokio::test]
async fn explicit_signoff_and_ordinary_questions_stay_with_the_owner() {
    let e = env().await;
    let (decision, _, asked) = ask_legacy(&e, questions::Signoff::Explicit).await;
    assert_eq!(asked["checkpoint"]["signoff"], "explicit");
    let said = comment(&e, Via::Browser, "Looks good to me!").await;
    let notice = &notices(&e, decision).await[0];
    assert!(
        notice.contains("requires the owner's explicit answer"),
        "{notice}"
    );
    assert!(!notice.contains("--outcome approve"), "{notice}");
    let state = &e.f().state;
    let error = checkpoint::decide(state, e.supervisor(), req(decision, said, Outcome::Approve))
        .await
        .unwrap_err();
    assert_eq!(error.0, "explicit_signoff_required");
    let rollback_op = Uuid::new_v4();
    let mut tx = e.pool.begin().await.unwrap();
    questions::answer_in(
        state,
        &mut tx,
        e.f().actor,
        questions::DecisionRevision::new(decision, 1),
        questions::Submission::new(rollback_op, "Request changes"),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    let task = e.f().selection.lineage.task_id;
    let wake_prefix =
        format!("Checkpoint answer recorded for task {task}, decision {decision}, revision 2.");
    let wakes = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM mailbox_messages WHERE starts_with(body, $1)",
        )
        .bind(&wake_prefix)
        .fetch_one(&e.pool)
    };
    assert_eq!(wakes().await.unwrap(), 0);
    // The owner signs off directly; a later comment decision changes nothing.
    let op = Uuid::new_v4();
    let button = action(
        "question.answer",
        decision,
        "1",
        json!({"operation_id":op,"expected_revision":"1","answer":"Signed off."}),
    );
    let (_, out) = send(&e.app, "POST", "/api/v1/actions", Via::Browser, button).await;
    assert_eq!(out["data"]["disposition"], "confirmed", "{out}");
    assert_eq!(wakes().await.unwrap(), 1);
    let mut late = req(decision, said, Outcome::ChangesRequested);
    late.expected_revision = 2;
    assert_eq!(
        checkpoint::decide(state, e.supervisor(), late)
            .await
            .unwrap_err()
            .0,
        "already_answered"
    );
    assert_eq!(question_state(&e, decision).await["answer"], "Signed off.");

    // An ordinary owner question is never answered from a comment, and
    // comments on the result queue nothing for it.
    let (node, attempt, ordinary) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at) VALUES($1,'ordinary-question',$2,'test',1,now())")
        .bind(node).bind(Uuid::new_v4().to_string()).execute(&e.pool).await.unwrap();
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,TRUE,'{}')")
        .bind(attempt).bind(Uuid::new_v4()).bind(node).bind(Uuid::new_v4()).bind(Uuid::new_v4()).execute(&e.pool).await.unwrap();
    sqlx::query("INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,project_id,workspace_id,task_id,session,attempt_generation,question,question_digest,subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,'{}',1,'Which database?','test','1',1,'pending',$8,$9,$10)")
        .bind(ordinary).bind(attempt).bind(Uuid::new_v4()).bind(node).bind(e.project()).bind(e.f().selection.lineage.workspace_id).bind(Uuid::new_v4())
        .bind((NOW + 3_600_000) as i64).bind(Uuid::new_v4()).bind(NOW as i64)
        .execute(&e.pool).await.unwrap();
    let later = comment(&e, Via::Browser, "LGTM").await;
    assert!(delivery_states(&e, ordinary).await.is_empty());
    assert_eq!(
        checkpoint::decide(
            state,
            e.supervisor(),
            req(ordinary, later, Outcome::Approve)
        )
        .await
        .unwrap_err()
        .0,
        "not_a_checkpoint"
    );
    let (_, shown) = send(
        &e.app,
        "GET",
        &format!("/api/questions/decisions/{ordinary}"),
        Via::Browser,
        Value::Null,
    )
    .await;
    assert_eq!(shown["item"]["checkpoint"], Value::Null, "{shown}");
}

#[tokio::test]
async fn queued_feedback_survives_restart_and_concurrent_answers_record_one() {
    let e = env().await;
    let (decision, _, _) = ask(&e, questions::Signoff::Comment).await;
    // The server stops between committing the comment and delivering it.
    sqlx::raw_sql("CREATE FUNCTION fail_checkpoint_delivery() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'synthetic stop'; END $$; CREATE TRIGGER fail_checkpoint_delivery BEFORE UPDATE ON checkpoint_feedback_deliveries FOR EACH ROW EXECUTE FUNCTION fail_checkpoint_delivery();")
        .execute(&e.pool)
        .await
        .unwrap();
    let said = comment(&e, Via::Browser, "LGTM, ship it").await;
    assert_eq!(delivery_states(&e, decision).await, ["queued"]);
    sqlx::raw_sql("DROP TRIGGER fail_checkpoint_delivery ON checkpoint_feedback_deliveries; DROP FUNCTION fail_checkpoint_delivery();")
        .execute(&e.pool)
        .await
        .unwrap();
    // After the restart, two reconciliation passes race; one notice results.
    let restarted = e.f().state.clone();
    let (a, b) = tokio::join!(
        checkpoint::deliver_pending(&restarted, 64),
        checkpoint::deliver_pending(&e.f().state, 64)
    );
    assert_eq!(a.unwrap() + b.unwrap(), 1);
    assert_eq!(delivery_states(&e, decision).await, ["delivered"]);
    assert_eq!(notices(&e, decision).await.len(), 1);

    // The owner's button answer and the supervisor's comment approval race:
    // exactly one answers, the other is refused, and nothing is recorded twice.
    let op = Uuid::new_v4();
    let button = action(
        "question.answer",
        decision,
        "1",
        json!({"operation_id":op,"expected_revision":"1","option_id":"approve"}),
    );
    let approve = req(decision, said, Outcome::Approve);
    let second = req(decision, said, Outcome::Approve);
    let (direct, from_comment, again) = tokio::join!(
        send(&e.app, "POST", "/api/v1/actions", Via::Browser, button),
        checkpoint::decide(&e.f().state, e.supervisor(), approve),
        checkpoint::decide(&e.f().state, e.supervisor(), second),
    );
    let direct_won = direct.1["data"]["disposition"] == "confirmed";
    let comment_wins = [&from_comment, &again].iter().filter(|r| r.is_ok()).count();
    assert_eq!(
        usize::from(direct_won) + comment_wins,
        1,
        "{direct:?} {from_comment:?} {again:?}"
    );
    for refused in [&from_comment, &again]
        .into_iter()
        .filter_map(|r| r.as_ref().err())
    {
        assert!(
            matches!(refused.0, "already_answered" | "stale_revision"),
            "{refused:?}"
        );
    }
    let (state, revision): (String, i64) = sqlx::query_as(
        "SELECT state,decision_revision FROM question_decisions WHERE decision_id=$1",
    )
    .bind(decision)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!((state.as_str(), revision), ("answered", 2));
    let outcomes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM checkpoint_comment_outcomes WHERE decision_id=$1")
            .bind(decision)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(outcomes, i64::try_from(comment_wins).unwrap());
    // Feedback arriving after the answer has nothing left to decide.
    let late = comment(&e, Via::Browser, "Looks good to me!").await;
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM checkpoint_feedback_deliveries WHERE comment_id=$1)"
        )
        .bind(late)
        .fetch_one(&e.pool)
        .await
        .unwrap()
    );
}

/// Task 500022fb: a project supervisor comments on a result in its own
/// project through the owner bridge; another project's supervisor is refused.
#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn project_supervisor_comments_on_its_own_projects_result_only() {
    use crate::common::supervisor::{supervised, supervisor_token};
    let e = env().await;
    let state = &e.f().state;
    let owner = aq_server::build_admin_router(state.clone());
    let machine = aq_server::build_worker_router_with_owner_app(state.clone(), owner);
    let version: i64 =
        sqlx::query_scalar("SELECT version FROM result_aggregates WHERE result_id=$1")
            .bind(e.result)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    let params = |body: &str| {
        json!({"operation_id":Uuid::new_v4(),"expected_version":version.to_string(),
            "body":body,"anchor":{"kind":"result"},"follow":false,
            "result_id":e.result,"revision":e.revision})
    };
    // A second bound project with its own supervisor.
    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
        SELECT $1,1,jsonb_set(binding,'{project_id}',to_jsonb($1::text)),validated_at_ms,binding_observation
        FROM project_execution_bindings WHERE project_id=$2")
        .bind(other).bind(e.project()).execute(&e.pool).await.unwrap();
    let foreign = supervisor_token(state, &e.pool, Some(other)).await;
    let (status, out) = supervised(&machine, &foreign, "result.comment", params("Not mine")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    assert_eq!(out["message"], "Result belongs to another project", "{out}");

    let token = supervisor_token(state, &e.pool, Some(e.project())).await;
    let (status, out) = supervised(&machine, &token, "result.comment", params("Reviewed")).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["data"]["disposition"], "confirmed", "{out}");
    let bodies: Vec<String> = sqlx::query_scalar("SELECT r.body FROM result_comment_revisions r JOIN result_comments c ON c.id=r.comment_id JOIN result_threads t ON t.id=c.thread_id WHERE t.report_id=$1 ORDER BY r.recorded_at_ms")
        .bind(e.report())
        .fetch_all(&e.pool)
        .await
        .unwrap();
    assert_eq!(
        bodies,
        ["Reviewed"],
        "only the own project's comment is recorded"
    );
}
