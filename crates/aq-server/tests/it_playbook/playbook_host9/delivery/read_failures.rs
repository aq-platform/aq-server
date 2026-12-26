//! Task 89baa3bb. In production every delivery run of task 260ffb23 (PR
//! #1123, held result 2e87650a) ended at its first step: the host answered
//! the delivery `work.read` `unknown` about 0.1 s after taking it, recovery
//! closed it at its deadline, and the result was announced again two minutes
//! later, fifteen times in thirty minutes, so delivery never decided on the
//! result. Other tasks read fine.
//!
//! Cause: the read's answer is retained as its effect's final row, and that
//! row's receipt was bounded at 16384 bytes. A catalog 2.14.0 answer carries
//! the task's description and acceptance criteria (8192 bytes each), the
//! result's conclusion (4096) and the failed checks' log (16384), up to the
//! contract's 65536 bytes. A task with long facts failed the check on every
//! read; the check violation maps to `Error::Unknown`, which the delivery
//! read does not retain, so each run ended unknown at the same place.
use super::*;
use aq_playbook_host::{model::canonical_bytes, runner::DispatchResult};
use aq_server::playbooks::domain::{Error, host_rejection, host_values};

fn catalog_2_14() -> aq_playbook_host::model::Registry {
    serde_json::from_str(include_str!(
        "../../../../../../vendor/aq-host-catalog-2.14.0/registry.json"
    ))
    .unwrap()
}

/// Two tasks with long facts and pull requests whose checks failed with a
/// long log (as 260ffb23 on #1123 and 312c8c59 on #1149 were), read under
/// catalog 2.14.0 (the delivery source's): each answer is observed and
/// retained like any other.
#[tokio::test]
async fn a_read_whose_answer_outgrows_16_kib_is_observed_and_retained() {
    let h = delivery(false).await;
    let pool = h.pool().await;
    let namespace = &h.service.namespace;
    for (number, read_id) in [(1123_i64, "long-read"), (1149, "long-read-second")] {
        let (task, _) = h.stopped(h.scope.project_id, "success");
        {
            let mut nodes = h.graph.nodes.lock().unwrap();
            let node = nodes.get_mut(&task).unwrap();
            node["body"] = json!("Describe the observed failure and its evidence. ".repeat(200));
            node["acceptance_criteria"] =
                json!("1. The named check passes on PostgreSQL 17. ".repeat(200));
        }
        let conclusion = format!("Criterion 1: met - {}", "evidence ".repeat(600));
        (h.port.latest.lock().unwrap().get_mut(&task).unwrap()).conclusion = conclusion;
        let head = "c".repeat(40);
        let log = "FAIL [0.010s] it_playbook::delivery::checks\n".repeat(400);
        sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,checks_failed,checks_head,checks_log_head,checks_log_tail,updated_at_ms)
                     VALUES($1,$2,$3,'open','mergeable','failed','[\"lint\"]',$4,$4,$5,$6)")
            .bind(task).bind(number).bind(format!("https://example.test/pr/{number}")).bind(&head).bind(&log).bind(h.clock())
            .execute(&pool).await.unwrap();
        let input = json!({"subject": {"id": task.to_string(), "revision": 1}});
        let mut intent = h.intent(read_id, "work.read", input);
        intent.command = catalog_2_14().commands["work.read"].clone();

        // Before the fix: `Err(Error::Unknown)` here, on every read.
        let read = h.try_run(&intent).await.unwrap();
        assert_eq!(read.outcome, "observed", "#{number}");
        intent.command.outcomes["observed"]
            .validate(&read.output)
            .unwrap();
        let facts = &read.output["facts"];
        for (fact, bytes) in [
            ("description", 8192),
            ("acceptance_criteria", 8192),
            ("conclusion", 4096),
            ("checks_log", 16384),
        ] {
            assert_eq!(
                facts[fact].as_str().unwrap().len(),
                bytes,
                "#{number} {fact}"
            );
        }
        assert_eq!(facts["failed_checks_head"], head);
        let bytes = canonical_bytes(&read.output).unwrap().len();
        assert!(bytes > 16384, "#{number}: the answer is {bytes} bytes");
        assert!(
            bytes <= intent.command.max_payload_bytes,
            "#{number}: {bytes}"
        );
        // Retained as the effect's one final row: a replay gives it back.
        let rows = super::super::adapters::effect_rows(&pool, namespace, read_id);
        assert_eq!(rows.await, 1, "#{number}");
        assert_eq!(h.try_run(&intent).await.unwrap(), read, "#{number}");
    }
    // Other commands keep their bound.
    let other = sqlx::query(
        "INSERT INTO playbook_effects(namespace_id,generation,intent_id,run_id,command_name,request_digest,command_fingerprint,input_digest,grant_id,grant_revision,operation_id,status,receipt,created_at_ms)
         SELECT namespace_id,generation,'long-route',run_id,'work.route',request_digest,command_fingerprint,input_digest,grant_id,grant_revision,$2,'routed',receipt,created_at_ms
         FROM playbook_effects WHERE namespace_id=$1 AND intent_id='long-read'",
    )
    .bind(namespace.namespace_id)
    .bind(Uuid::new_v4())
    .execute(&pool)
    .await;
    let violation = other.unwrap_err();
    assert_eq!(
        violation
            .as_database_error()
            .and_then(|e| e.code())
            .as_deref(),
        Some("23514")
    );
}

/// The failure that does not settle the same way on consecutive delivery
/// runs of one task (here the task's Graph node read) is refused at the
/// second run, with a cause that names the step, and the supervisor gets
/// one finding for the task; a read that settles starts the count again.
#[tokio::test]
async fn a_read_failing_at_the_same_step_on_consecutive_runs_is_refused_with_that_step() {
    let h = delivery(false).await;
    let pool = h.pool().await;
    let namespace = &h.service.namespace;
    let (task, _) = h.stopped(h.scope.project_id, "success");
    let input = json!({"subject": {"id": task.to_string(), "revision": 1}});
    let read = |id: &str, run: &str| {
        let mut intent = h.intent(id, "work.read", input.clone());
        intent.run = run.into();
        intent
    };
    let runs = || {
        sqlx::query_scalar::<_, i32>(
            "SELECT read_failure_runs FROM delivery_tasks WHERE task_id=$1",
        )
        .bind(task)
        .fetch_one(&pool)
    };
    h.graph.unavailable.store(true, Ordering::SeqCst);
    // The first run's failure may be transient: unknown, nothing kept.
    for id in ["first", "first-again"] {
        let unknown = h.try_run(&read(id, "event-run-1")).await;
        assert_eq!(unknown.unwrap_err(), Error::Unknown, "{id}");
        assert_eq!(
            super::super::adapters::effect_rows(&pool, namespace, id).await,
            0
        );
    }
    // Two reads of one run are one run.
    assert_eq!(runs().await.unwrap(), 1);
    assert_eq!(refusal_notices(&pool, task).await, 0);

    // The next run fails at the same step: refused, with the step as cause.
    let second = read("second", "event-run-2");
    let refused = h.try_run(&second).await.unwrap();
    assert_eq!(refused.outcome, "refused");
    let reason = host_rejection::ReadStep::GraphNode.reason();
    assert!(matches!(
        host_values::dispatch_result(refused.clone(), &second),
        DispatchResult::Rejected { reason: r } if r == reason
    ));
    let cause = host_rejection::view(&refused.output).expect("a typed cause");
    assert_eq!(
        (cause.class.as_str(), cause.code.as_str()),
        ("permanent", "read_failed_graph_node")
    );
    assert!(!refused.output.to_string().contains(&task.to_string()));
    let mut db = pool.acquire().await.unwrap();
    let ids = ["second".to_string()];
    let causes = host_rejection::closed_causes(&mut db, namespace, &ids);
    assert_eq!(causes.await.unwrap().get("second"), Some(&cause));
    // A replay gives the same refusal.
    assert_eq!(h.try_run(&second).await.unwrap(), refused);
    // The supervisor's finding names the task, the command and the step.
    assert_eq!(refusal_notices(&pool, task).await, 1);
    let finding: String = sqlx::query_scalar(
        "SELECT request->>'input' FROM internal_tasks WHERE purpose='playbook_call' AND affected_kind='task' AND affected_id=$1",
    )
    .bind(task.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        finding,
        "playbook_command_refused:work.read:read_failed_graph_node"
    );
    // A third run is refused at once too, and raises no second finding.
    let third = h.try_run(&read("third", "event-run-3")).await.unwrap();
    assert_eq!(third.outcome, "refused");
    assert_eq!(runs().await.unwrap(), 3);
    assert_eq!(refusal_notices(&pool, task).await, 1);

    // The step answers again: the read is observed and the count ends.
    h.graph.unavailable.store(false, Ordering::SeqCst);
    let observed = h.try_run(&read("observed", "event-run-4")).await.unwrap();
    assert_eq!(observed.outcome, "observed");
    assert_eq!(runs().await.unwrap(), 0);
    // A later failure is a first one again.
    h.graph.unavailable.store(true, Ordering::SeqCst);
    let unknown = h.try_run(&read("later", "event-run-5")).await;
    assert_eq!(unknown.unwrap_err(), Error::Unknown);
    assert_eq!(runs().await.unwrap(), 1);
}
