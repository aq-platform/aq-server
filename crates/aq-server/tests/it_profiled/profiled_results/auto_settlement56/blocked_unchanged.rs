//! P54: a stopped Git-granted attempt's source custody is one read of its task
//! branch in aq-git. Real result, settlement and admission owners; synthetic
//! launch export and AQ Git peer.
use super::super::pushed_ref::{TaskRef, task_ref};
use super::*;
use aq_admission::transport::ProcessOutcome;
use aq_server::profiled_execution::{replacement as admission, source_exports};

const DONE: &str =
    "Outcome: done; Changes: none; Copied: none; Codex exit 0; Result: nothing to change";
const BLOCKED: &str =
    "Outcome: blocked; Changes: none; Copied: none; Codex exit 0; Result: missing input";
const FAILED: &str =
    "Outcome: failed; Changes: none; Copied: none; Codex exit 1; Result: tests fail";
const CHANGED: &str =
    "Outcome: {}; Changes: 2 files; Copied: 2 files; Codex exit 0; Result: partial work";

/// Done, blocked and failed, each with its unchanged conclusion.
fn outcomes() -> [(ProcessOutcome, &'static str, &'static str); 3] {
    [
        (ProcessOutcome::Success, "done", DONE),
        (ProcessOutcome::Failed, "blocked", BLOCKED),
        (ProcessOutcome::Failed, "failed", FAILED),
    ]
}

/// A stopped result held by delivery policy, reported without a pushed ref,
/// on a grant whose lease is absent (the task branch did not exist).
pub(super) async fn with_context(
    outcome: ProcessOutcome,
    conclusion: &str,
    turns: Option<u32>,
) -> (Fixture, ResultReport, TaskRef) {
    let (mut f, start, mut report) = Box::pin(prepare_with_policy_checks(
        true,
        false,
        None,
        false,
        Some(default_policy("not_required")),
        true,
    ))
    .await;
    let auth = context(&f).await;
    let mut stop = common::native_started::stop_request(&start);
    stop.evidence.reason = transport::StopReason::Reconciliation;
    stopped::record(&f.state, &auth, &stop).await.unwrap();
    report.stop = stop.evidence;
    report.outcome = outcome;
    report.agent_turns = turns;
    report.conclusion = Label::new(conclusion).unwrap();
    let served = task_ref(&mut f, &mut report).await;
    results::record_pushed(&f.state, &auth, &report, &Default::default())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms)
                 VALUES($1,$2,'held','policy',$3) ON CONFLICT DO NOTHING",
    )
    .bind(report.report_id)
    .bind(f.selection.lineage.task_id)
    .bind(NOW as i64)
    .execute(&f.db.pool().await)
    .await
    .unwrap();
    super::replacement::seed_native_offer_clock(&f.db.pool().await, report.binding.attempt_id)
        .await;
    (f, report, served)
}

pub(crate) async fn link_base(f: &Fixture, report: &ResultReport, served: &TaskRef) -> Uuid {
    let source = &f.profiled.source;
    let operation = Uuid::new_v4();
    let request = source_exports::Request {
        schema_version: 1,
        operation_id: operation,
        project_id: f.selection.lineage.project_id,
        project_revision: 1,
        repository_id: source.repository_id,
        logical_identity: source.logical_identity.clone(),
        binding_generation: source.binding_generation,
        base: source.base.clone(),
        source_retention_handle: Uuid::new_v4(),
        source_observation: f.profiled.offer.manifest.bindings.source.clone(),
    };
    let token = source_exports::synthetic_reserved_export(request.clone(), 2097152).unwrap();
    let fact = common::source_exports::synthetic_fact(&token);
    *served.retention.lock().unwrap() = Some(serde_json::from_slice::<Value>(&fact.canonical_bytes().unwrap()).unwrap()["retention_inspection"].clone());
    let encoded = request.clone().encode().unwrap();
    let mut tx = f.db.pool().await.begin().await.unwrap();
    sqlx::query("INSERT INTO profiled_source_exports(operation_id,project_id,request_bytes,request_digest,reserved_bytes,charged_bytes,state)
        VALUES($1,$2,$3,$4,$5,$5,'pending')")
        .bind(operation).bind(request.project_id).bind(encoded.bytes).bind(encoded.digest.as_str())
        .bind(token.reserved_bytes() as i64).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    source_exports::finalize(&f.state, &token, &fact)
        .await
        .unwrap();
    let SessionIdentity::Remote { session_id, .. } = report.binding.session else {
        unreachable!()
    };
    let manifest = aq_worker_protocol::TransferManifest {
        transfer_id: operation,
        role: aq_worker_protocol::SourceRole::Base,
        checkpoint: source.base.clone(),
        attempt: aq_worker_protocol::AttemptRef {
            attempt_id: report.binding.attempt_id,
            session_id,
            generation: report.binding.assignment_generation,
        },
        resolved_spec_digest: report.binding.execution_spec_digest.as_str().into(),
        source: source.clone(),
        artifact_id: operation,
        manifest_digest: fact.manifest_digest().as_str().into(),
        bundle_digest: Some(fact.bundle_digest().as_str().into()),
        manifest_bytes: fact.manifest_bytes().len() as u64,
        bundle_bytes: fact.bundle_bytes(),
    };
    let mut tx = f.db.pool().await.begin().await.unwrap();
    assert!(
        request
            .bind_base_locked(&mut tx, f.node.node_id, &manifest)
            .await
            .unwrap()
    );
    tx.commit().await.unwrap();
    operation
}

async fn pass(
    f: &Fixture,
    report: &ResultReport,
) -> aq_server::profiled_execution::settlement::ReplacementFacts {
    settlement::record_replacement_facts(&f.state, report.report_id)
        .await
        .unwrap()
}

async fn retention(f: &Fixture, report: &ResultReport) -> Value {
    sqlx::query_scalar("SELECT state->'retention' FROM profiled_authority_hot WHERE attempt_id=$1")
        .bind(report.binding.attempt_id)
        .fetch_one(&f.db.pool().await)
        .await
        .unwrap()
}

/// Every hold of the task: reason, `ends_on`, how it was cleared, commented.
async fn holds(f: &Fixture) -> Vec<(String, Value, Option<String>, bool)> {
    sqlx::query_as(
        "SELECT reason,ends_on,cleared_by,commented FROM task_holds WHERE task_id=$1 ORDER BY held_at",
    )
    .bind(f.selection.lineage.task_id)
    .fetch_all(&f.db.pool().await)
    .await
    .unwrap()
}

/// Custody is retained in one pass, with no hold and nothing for a person to do,
/// and only the delivery policy hold still gates the task.
async fn retained_in_one_pass(f: &Fixture, report: &ResultReport, served: &TaskRef) -> Value {
    // A zero-turn result is settled on receipt, so its read may come first.
    let facts = pass(f, report).await;
    assert!(facts.source_retained && facts.effects_quiescent);
    assert_eq!(*served.calls.lock().unwrap(), 1);
    let kept = retention(f, report).await;
    assert_eq!(kept["kind"], "retained");
    assert_eq!(
        kept["receipt"]["id"],
        format!("aq.git-task-ref/{}", report.report_id)
    );
    assert!(holds(f).await.is_empty());
    assert_eq!(
        admission::assess_task(&f.state, f.selection.lineage.task_id, NOW)
            .await
            .unwrap(),
        admission::Assessment::Blocked("delivery_policy_held")
    );
    // A later pass reads nothing more and changes nothing.
    assert!(!pass(f, report).await.changed);
    assert_eq!(*served.calls.lock().unwrap(), 1);
    kept
}

#[tokio::test]
async fn a_branch_moved_from_the_lease_retains_the_source() {
    for (outcome, word, _) in outcomes() {
        let (f, report, served) =
            Box::pin(with_context(outcome, &CHANGED.replace("{}", word), None)).await;
        *served.at.lock().unwrap() = Some("4".repeat(40));
        retained_in_one_pass(&f, &report, &served).await;
    }
}

#[tokio::test]
async fn a_result_that_changed_nothing_needs_no_source() {
    for (outcome, _, conclusion) in outcomes() {
        let (f, report, served) = Box::pin(with_context(outcome, conclusion, None)).await;
        retained_in_one_pass(&f, &report, &served).await;
    }
}

#[tokio::test]
async fn a_result_with_no_agent_turn_needs_no_source() {
    for (outcome, word, _) in outcomes() {
        let (f, report, served) =
            Box::pin(with_context(outcome, &CHANGED.replace("{}", word), Some(0))).await;
        retained_in_one_pass(&f, &report, &served).await;
    }
}

/// Whether the attempt's git grant still accepts a push.
async fn grant_live(f: &Fixture, report: &ResultReport) -> bool {
    let pool = f.db.pool().await;
    let attempt = report.binding.attempt_id;
    let node: Uuid =
        sqlx::query_scalar("SELECT node_id FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&pool)
            .await
            .unwrap();
    aq_delivery::git_grant::live(&pool, attempt, node)
        .await
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn a_reported_change_missing_from_the_branch_holds_until_the_push_arrives() {
    for (outcome, word, _) in outcomes() {
        let (f, report, served) =
            Box::pin(with_context(outcome, &CHANGED.replace("{}", word), None)).await;
        let task_ref = served.task_ref.clone();
        // A recorded result closes the grant, until a push is found owed.
        assert!(!grant_live(&f, &report).await);
        for _ in 0..2 {
            let facts = pass(&f, &report).await;
            assert!(!facts.source_retained && facts.effects_quiescent);
        }
        assert_eq!(retention(&f, &report).await["kind"], "pending");
        // One hold, named once, whatever the number of passes.
        let owed = (
            "source_push_owed".to_owned(),
            json!({"on": "ref_moved", "ref": task_ref, "from": null}),
            None,
            true,
        );
        assert_eq!(holds(&f).await, std::slice::from_ref(&owed));
        let words = aq_machine_control::holds::ends_on_words(&owed.1);
        assert!(words.contains("moves from absent"), "{words}");
        // The code a retry recovers through custody (task_execution).
        assert_eq!(
            admission::assess_task(&f.state, f.selection.lineage.task_id, NOW)
                .await
                .unwrap(),
            admission::Assessment::Blocked("replacement_source_retention_unknown")
        );
        // Supervisors act on it: nothing reaches the owner's needs-you list.
        let questions: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM human_decision_requests WHERE state='pending'),
                    (SELECT count(*) FROM question_decisions WHERE task_id=$1)",
        )
        .bind(f.selection.lineage.task_id)
        .fetch_one(&f.db.pool().await)
        .await
        .unwrap();
        assert_eq!(questions, (0, 0));
        // The owed push may still land after the report.
        assert!(grant_live(&f, &report).await);
        // The push arrives: the next pass retains the source and ends the hold.
        *served.at.lock().unwrap() = Some("4".repeat(40));
        let facts = pass(&f, &report).await;
        assert!(facts.source_retained && facts.changed);
        assert!(
            !grant_live(&f, &report).await,
            "custody settled, grant closed"
        );
        let ended = holds(&f).await;
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].2.as_deref(), Some("ended"));
        let comments: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM task_comments WHERE task_id=$1 AND body LIKE '%source_push_owed%'",
        )
        .bind(f.selection.lineage.task_id)
        .fetch_one(&f.db.pool().await)
        .await
        .unwrap();
        assert_eq!(comments, 2, "the hold and its end, each named once");
    }
}

/// R30: the owed push opens the grant by itself. While another hold is the
/// task's current one, no `source_push_owed` hold can be recorded, and the push
/// must still be accepted, or it could never arrive.
#[tokio::test]
async fn an_owed_push_opens_the_grant_while_another_hold_is_current() {
    let (f, report, served) = Box::pin(with_context(
        ProcessOutcome::Success,
        &CHANGED.replace("{}", "done"),
        None,
    ))
    .await;
    let at = (f.selection.lineage.project_id, f.selection.lineage.task_id);
    let mut conn = f.db.pool().await.acquire().await.unwrap();
    let by = ("the owner", "waiting for a deploy");
    aq_machine_control::holds::pause(&mut conn, at, Uuid::new_v4(), by, None, chrono::Utc::now())
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert!(!grant_live(&f, &report).await);
    assert!(!pass(&f, &report).await.source_retained);
    let current = |holds: Vec<(String, Value, Option<String>, bool)>| {
        let reasons = holds.into_iter().map(|h| (h.0, h.2));
        reasons.collect::<Vec<_>>()
    };
    let paused = [("paused".to_owned(), None)];
    assert_eq!(current(holds(&f).await), paused);
    assert!(grant_live(&f, &report).await, "the owed push may land");
    // The push arrives: custody settles, the grant closes, the pause stays.
    *served.at.lock().unwrap() = Some("4".repeat(40));
    assert!(pass(&f, &report).await.source_retained);
    assert!(!grant_live(&f, &report).await);
    assert_eq!(current(holds(&f).await), paused);
}

#[tokio::test]
async fn an_unreadable_branch_changes_nothing_and_is_read_again() {
    let (mut f, report, served) =
        Box::pin(with_context(ProcessOutcome::Failed, BLOCKED, None)).await;
    let working = f.state.source_retention.clone().unwrap();
    let mut config = working.config.clone();
    config.git_socket = config.git_socket.with_file_name("absent.sock");
    f.state.source_retention = Some(std::sync::Arc::new(
        aq_server::source_retention::Runtime::new(config).unwrap(),
    ));
    assert!(!pass(&f, &report).await.source_retained);
    assert_eq!(retention(&f, &report).await["kind"], "pending");
    assert!(holds(&f).await.is_empty());
    f.state.source_retention = Some(working);
    retained_in_one_pass(&f, &report, &served).await;
}

#[tokio::test]
async fn a_retry_gives_up_the_owed_push_and_reruns_from_the_last_pushed_head() {
    let (f, report, served) = Box::pin(with_context(
        ProcessOutcome::Failed,
        &CHANGED.replace("{}", "blocked"),
        None,
    ))
    .await;
    assert!(!pass(&f, &report).await.source_retained);
    assert_eq!(holds(&f).await[0].0, "source_push_owed");
    let task = f.selection.lineage.task_id;
    settlement::recover_held_for_retry(&f.state, task)
        .await
        .unwrap();
    let kept = retention(&f, &report).await;
    assert_eq!(kept["kind"], "retained");
    let ended = holds(&f).await;
    assert_eq!(ended[0].2.as_deref(), Some("ended"));
    assert!(!grant_live(&f, &report).await);
    assert_eq!(*served.calls.lock().unwrap(), 2);
}
