//! Catalog 2.3.0 decision commands (Epic 0, spec 0016 section 6.2):
//! `work.complete`, `work.return`, `work.hold` and `supervisor.notify`. The
//! server's settlement is the fake [`super::Settle`]; its fences and the
//! Graph are tested with a recorded result in
//! `it_profiled::profiled_results::auto_settlement56::playbook`.
use super::{D, delivery};
use aq_playbook_host::runner::Intent;
use aq_server::playbooks::{
    domain::{Error, delivery_decisions::Settled},
    host_adapters::HostResult,
};
use serde_json::{Value, json};
use uuid::Uuid;

type Decision = (String, Option<String>, Option<String>, Option<bool>);

fn decide(task: Uuid, result: Uuid) -> Value {
    json!({"task": task.to_string(), "result_id": result.to_string()})
}
/// A `work.return` input without a detail that does not update from main.
fn back(task: Uuid, result: Uuid, reason: &str) -> Value {
    json!({"task": task.to_string(), "result_id": result.to_string(),
        "reason": reason, "update_from_main": false})
}
fn hold(task: Uuid, result: Uuid, reason: &str) -> Value {
    json!({"task": task.to_string(), "result_id": result.to_string(), "reason": reason})
}
fn notice(project: Uuid, identity: &str, text: &str) -> Value {
    json!({"project": project.to_string(), "identity": identity, "text": text})
}
/// `intent` dispatched by the event run `run` instead of a synthetic one.
fn in_run(mut intent: Intent, run: &str) -> Intent {
    intent.run = run.into();
    intent
}
/// The recorded decision of a returned result.
fn returned_for(reason: &str, detail: Option<&str>, update: bool) -> Decision {
    let detail = detail.map(Into::into);
    ("returned".into(), Some(reason.into()), detail, Some(update))
}
/// The recorded decision of a held result.
fn held_for(reason: &str) -> Decision {
    ("held".into(), Some(reason.into()), None, None)
}
fn refused(reason: &str) -> HostResult {
    HostResult {
        outcome: "refused".into(),
        output: json!({"reason": reason}),
    }
}
fn empty(outcome: &str) -> HostResult {
    HostResult {
        outcome: outcome.into(),
        output: json!({}),
    }
}

impl D {
    /// The task's next attempt recorded a newer result; the earlier one stays known.
    fn next_result(&self, task: Uuid) -> Uuid {
        let mut latest = self.port.latest.lock().unwrap();
        let latest = latest.get_mut(&task).unwrap();
        latest.result_id = Uuid::new_v4();
        latest.attempt_id = Uuid::new_v4();
        (self.port.known.lock().unwrap()).insert((task, latest.result_id));
        latest.result_id
    }
    /// A replacement report from the same attempt, with its graph and Git facts unchanged.
    pub(super) fn supersede_report(&self, task: Uuid) -> Uuid {
        let mut latest = self.port.latest.lock().unwrap();
        let latest = latest.get_mut(&task).unwrap();
        latest.result_id = Uuid::new_v4();
        (self.port.known.lock().unwrap()).insert((task, latest.result_id));
        latest.result_id
    }

    async fn decision(&self, result: Uuid) -> Option<Decision> {
        let sql = "SELECT decision,reason,detail,update_from_main FROM delivery_decisions WHERE result_id=$1";
        let query = sqlx::query_as(sql).bind(result);
        query.fetch_optional(&self.pool().await).await.unwrap()
    }
    async fn refused_return_receipt(&self, intent: &str) -> Value {
        sqlx::query_scalar(
            "SELECT receipt FROM playbook_effects WHERE namespace_id=$1 AND generation=1
             AND intent_id=$2 AND command_name='work.return' AND status='refused'",
        )
        .bind(self.service.namespace.namespace_id)
        .bind(intent)
        .fetch_one(&self.pool().await)
        .await
        .unwrap()
    }
    async fn returns(&self, task: Uuid) -> Value {
        self.read(task).await.output["facts"]["returns"].clone()
    }
    fn settled(&self) -> Vec<(String, Uuid)> {
        self.settle.calls.lock().unwrap().clone()
    }
    fn answers(&self, answer: Settled) {
        *self.settle.answer.lock().unwrap() = answer;
    }
    async fn messages(&self, body: &str) -> i64 {
        let sql = r#"SELECT count(*) FROM mailbox_messages WHERE body=$1 AND sender='{"kind":"system","component":"internal_work"}'::jsonb"#;
        let query = sqlx::query_scalar(sql).bind(body);
        query.fetch_one(&self.pool().await).await.unwrap()
    }
}

#[tokio::test]
async fn delivery_uses_the_command_task_even_for_another_projects_event() {
    let h = delivery(true).await;
    let (source, event) = h.stopped(h.scope.project_id, "success");
    let run = h.event_run(source).await;
    let (task, target) = h.stopped(h.other_project, "success");
    let publish = in_run(
        h.intent("publish", "branch.publish", json!({"task":task})),
        &run,
    );
    assert_eq!(h.try_run(&publish).await.unwrap().outcome, "accepted");
    let frozen: Value = sqlx::query_scalar(
        "SELECT request->'result_ready' FROM playbook_host_operations WHERE intent_id='publish'",
    )
    .fetch_one(&h.pool().await)
    .await
    .unwrap();
    assert_eq!(frozen["result_id"], json!(target.result_id));
    assert_eq!(frozen["project_id"], json!(target.project_id));
    let held = in_run(
        h.intent("hold", "work.hold", hold(task, target.result_id, "policy")),
        &run,
    );
    assert_eq!(h.try_run(&held).await.unwrap(), empty("held"));
    let done = in_run(
        h.intent("done", "work.complete", decide(task, target.result_id)),
        &run,
    );
    assert_eq!(h.try_run(&done).await.unwrap(), empty("completed"));
    assert_eq!(h.decision(event.result_id).await, None);
}

#[tokio::test]
async fn delivery_refuses_a_grant_without_publish_even_when_its_authority_matches() {
    let h = delivery(false).await;
    let (task, _) = h.stopped(h.scope.project_id, "success");
    let mut scope = h.scope.clone();
    assert!(scope.capabilities.remove("branch.publish"));
    let grant = Uuid::new_v4();
    h.service
        .grant(h.f.actor, grant, scope.clone(), h.clock() + 60_000)
        .await
        .unwrap();
    let mut intent = h.intent("publish", "branch.publish", json!({"task":task}));
    intent.authority = super::CatalogProfile::Host10
        .authority(grant, 1, &scope)
        .unwrap();
    assert_eq!(
        h.service
            .host_dispatch(&h.runtime, grant, 1, &intent)
            .await
            .unwrap_err(),
        Error::Forbidden
    );
    let operations: i64 = sqlx::query_scalar("SELECT count(*) FROM playbook_host_operations")
        .fetch_one(&h.pool().await)
        .await
        .unwrap();
    assert_eq!(operations, 0);
}

#[tokio::test]
async fn work_complete_completes_the_latest_result_and_replays_its_first_answer() {
    let h = delivery(false).await;
    h.activated().await;
    let (task, p) = h.stopped(h.scope.project_id, "success");
    assert_eq!(h.asked().await, 1);
    let input = decide(task, p.result_id);
    let done = h.run("complete-1", "work.complete", input.clone()).await;
    assert_eq!(done, empty("completed"));
    assert_eq!(h.settled(), [("complete".to_string(), p.result_id)]);
    let decided = h.decision(p.result_id).await.unwrap();
    assert_eq!(decided, ("completed".into(), None, None, None));
    // A replay of the intent is its first answer; nothing is settled again.
    assert_eq!(
        h.run("complete-1", "work.complete", input.clone()).await,
        done
    );
    // So is another run's call on the completed result.
    let other = h.run("complete-2", "work.complete", input.clone()).await;
    assert_eq!(other, done);
    assert_eq!(h.settled().len(), 1);
    // The same intent with other input is a conflict, never a second effect.
    let changed = h.intent("complete-1", "work.complete", decide(task, Uuid::new_v4()));
    assert!(matches!(h.try_run(&changed).await, Err(Error::Conflict)));
    // A decided result is never announced again.
    h.later(10_000_000);
    assert_eq!(h.asked().await, 0);
}

#[tokio::test]
async fn work_complete_refuses_a_stale_unknown_or_fenced_result_and_changes_nothing() {
    let h = delivery(false).await;
    let (task, first) = h.stopped(h.scope.project_id, "success");
    let next = h.next_result(task);
    // Not the task's latest result: the newer one has its own run.
    let stale = h.run("stale", "work.complete", decide(task, first.result_id));
    assert_eq!(stale.await, refused("stale_result"));
    let unknown = h.run("unknown", "work.complete", decide(task, Uuid::new_v4()));
    assert_eq!(unknown.await, refused("unknown_result"));
    let odd = json!({"task": task.to_string(), "result_id": "not-a-result"});
    assert_eq!(
        h.run("odd-result", "work.complete", odd).await,
        refused("unknown_result")
    );
    let missing = h.run("missing", "work.complete", decide(Uuid::new_v4(), next));
    assert_eq!(missing.await, refused("unknown_task"));
    let odd = json!({"task": "not-a-task", "result_id": next.to_string()});
    assert_eq!(
        h.run("odd-task", "work.complete", odd).await,
        refused("unknown_task")
    );
    // A task of another project: not this namespace's to decide on.
    let (elsewhere, theirs) = h.stopped(h.other_project, "success");
    let foreign = h.run(
        "foreign",
        "work.complete",
        decide(elsewhere, theirs.result_id),
    );
    assert_eq!(foreign.await, refused("unknown_task"));
    assert!(h.settled().is_empty());
    // The settlement's fences (current attempt, report head, stop proof):
    // a result the attempt moved past is refused, and no decision is recorded.
    h.answers(Settled::Stale);
    let fenced = h.run("fenced", "work.complete", decide(task, next));
    assert_eq!(fenced.await, refused("stale_result"));
    assert_eq!(h.settled(), [("complete".to_string(), next)]);
    for result in [first.result_id, next] {
        assert_eq!(h.decision(result).await, None);
    }
}

#[tokio::test]
async fn installation_routing_decides_on_every_bound_project() {
    let h = delivery(true).await;
    let (elsewhere, theirs) = h.stopped(h.other_project, "success");
    let done = h.run(
        "foreign",
        "work.complete",
        decide(elsewhere, theirs.result_id),
    );
    assert_eq!(done.await, empty("completed"));
}

#[tokio::test]
async fn a_lost_settlement_answer_leaves_work_complete_pending_until_a_replay() {
    let h = delivery(false).await;
    let (task, p) = h.stopped(h.scope.project_id, "success");
    h.answers(Settled::Pending);
    let intent = h.intent("complete-lost", "work.complete", decide(task, p.result_id));
    assert!(matches!(h.try_run(&intent).await, Err(Error::Unknown)));
    assert_eq!(h.decision(p.result_id).await, None);
    // The replay resumes the pending intent: the same settlement again.
    h.answers(Settled::Completed);
    assert_eq!(h.try_run(&intent).await.unwrap(), empty("completed"));
    let calls = h.settled();
    assert_eq!(calls, vec![("complete".to_string(), p.result_id); 2]);
    assert_eq!(h.decision(p.result_id).await.unwrap().0, "completed");
}

async fn publication_driver(h: &D) -> aq_server::playbooks::driver::Driver {
    delivery_driver(h, "branch.publish").await
}

/// A driver whose active artifact, sealed on the delivery record's pinned
/// catalog (2.10.0), reads the task and then invokes the delivery `command`.
async fn delivery_driver(h: &D, command: &str) -> aq_server::playbooks::driver::Driver {
    use aq_playbook_authoring::{builtin, request};
    use aq_playbook_host::{Error, postgres_client as pg, postgres_storage as store, protected};
    use aq_playbooks_compiler::draft;
    use aq_server::playbooks::driver::Driver;
    use std::{collections::BTreeMap, time::Duration};

    h.service.retire_runtime(&h.runtime).await.unwrap();
    let (_task, _) = h.stopped(h.scope.project_id, "success");
    // The harness namespace is Host10 with or without spec 0017.
    let source = builtin::delivery(false);
    let catalog = request::pinned_catalog(&source).unwrap();
    let mut draft_value: Value = serde_json::from_str(include_str!(
        "../../fixtures/delivery_reads_the_task.draft.json"
    ))
    .unwrap();
    let step = &mut draft_value["steps"]["hold"];
    step["op"]["command"] = json!(command);
    step["op"]["input"]["fields"] = json!({
        "task":{"op":"ref","root":"input","path":["task"]}
    });
    step["edges"] = catalog.commands[command]
        .outcomes
        .keys()
        .map(|outcome| {
            let to = match outcome.as_str() {
                "accepted" | "published" | "passed" => "delivered",
                _ => "failed",
            };
            (outcome.clone(), json!(to))
        })
        .collect();
    let artifact = draft::seal(&draft::Workspace {
        markdown: "Publish the retained result.".into(),
        record: request::engine_record(&source, "delivery-publication-replay"),
        catalog: request::catalog_for(&source, &catalog).unwrap(),
        facts: BTreeMap::new(),
        draft: serde_json::from_value(draft_value).unwrap(),
    })
    .unwrap();
    let mut url = reqwest::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    url.set_path(h.f.db.options().get_database().unwrap());
    let driver = Driver::start(h.service.clone(), Default::default(), move || {
        let config: pg::Config = url.as_str().parse().unwrap();
        let client = config.connect(pg::NoTls).map_err(|_| Error::Unknown)?;
        let keys =
            store::ProtectionKeyring::new("test", BTreeMap::from([("test".into(), [9; 32])]))
                .unwrap();
        protected::storage(
            client,
            keys,
            Duration::from_secs(5),
            Duration::from_millis(500),
        )
    })
    .await
    .unwrap();
    driver.install(artifact.clone()).await.unwrap();
    driver
        .activate(source.binding, artifact.digest, h.grant, 1)
        .await
        .unwrap();
    driver
}

#[tokio::test]
async fn the_driver_recovers_the_original_publication_after_a_lost_acceptance() {
    let h = delivery(false).await;
    let driver = publication_driver(&h).await;
    driver.test_lose_next_host_reply("branch.publish");
    let pool = h.pool().await;
    let records = || {
        sqlx::query_as::<_, (Uuid, String)>(
            "SELECT operation_id,status FROM playbook_effects WHERE command_name='branch.publish'",
        )
        .fetch_all(&pool)
    };
    let mut original = Vec::new();
    for _ in 0..20 {
        driver.quantum().await.unwrap();
        original = records().await.unwrap();
        if !original.is_empty() {
            break;
        }
    }
    assert_eq!(original.len(), 1);
    assert_eq!(original[0].1, "accepted");
    // Advancing the driver's normal quanta is enough. An explicit recovery
    // request must not be necessary to retrieve the host's admission.
    h.later(15_000);
    for _ in 0..8 {
        driver.quantum().await.unwrap();
    }
    assert_eq!(records().await.unwrap(), original);
    assert_eq!(sqlx::query_scalar::<_,i64>(
        "SELECT count(*) FROM playbook_host_operations WHERE operation_id=$1 AND command_name='branch.publish'",
    ).bind(original[0].0).fetch_one(&pool).await.unwrap(), 1);
    let runs = driver
        .inspect_runs(h.f.actor, Default::default())
        .await
        .unwrap();
    assert_eq!(runs.items.len(), 1);
    assert_eq!(runs.items[0].status, "completed");
    driver.stop().await.unwrap();
}

/// The Host10 namespace's catalog (2.3.0) has no `branch.renumber_migrations`;
/// the engine takes 2.10.0's, and the driver must route its effect to the
/// host's delivery adapter rather than reject it (the 2026-11-29 live runs).
#[tokio::test]
async fn a_catalog_2_10_0_renumber_effect_reaches_the_host() {
    const RENUMBER: &str = "branch.renumber_migrations";
    let h = delivery(false).await;
    assert!(!h.service.registry().commands.contains_key(RENUMBER));
    let driver = delivery_driver(&h, RENUMBER).await;
    let pool = h.pool().await;
    let records = || {
        sqlx::query_as::<_, (Uuid, String)>(
            "SELECT operation_id,status FROM playbook_effects WHERE command_name=$1",
        )
        .bind(RENUMBER)
        .fetch_all(&pool)
    };
    let mut admitted = Vec::new();
    for _ in 0..20 {
        driver.quantum().await.unwrap();
        admitted = records().await.unwrap();
        if !admitted.is_empty() {
            break;
        }
    }
    assert_eq!(admitted.len(), 1, "the host recorded the effect");
    assert_eq!(admitted[0].1, "accepted");
    assert_eq!(sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM playbook_host_operations WHERE operation_id=$1 AND command_name=$2",
    ).bind(admitted[0].0).bind(RENUMBER).fetch_one(&pool).await.unwrap(), 1);
    // A failure's output is bounded by Settings `delivery-limits.check_log_bytes`.
    assert_eq!(sqlx::query_scalar::<_, Option<i64>>(
        "SELECT (request->>'check_log_bytes')::bigint FROM playbook_host_operations WHERE operation_id=$1",
    ).bind(admitted[0].0).fetch_one(&pool).await.unwrap(), Some(16_384));
    let runs = driver
        .inspect_runs(h.f.actor, Default::default())
        .await
        .unwrap();
    assert_eq!(runs.items.len(), 1);
    let run = driver
        .inspect_run_timeline(h.f.actor, runs.items[0].id.clone(), Default::default())
        .await
        .unwrap();
    let effect = run.effects.items.iter().find(|e| e.command == RENUMBER);
    assert_ne!(effect.unwrap().status, "rejected");
    // The operation completes through the namespace's completion path too.
    let mut status = String::new();
    for _ in 0..20 {
        driver.quantum().await.unwrap();
        status =
            sqlx::query_scalar("SELECT status FROM playbook_host_operations WHERE operation_id=$1")
                .bind(admitted[0].0)
                .fetch_one(&pool)
                .await
                .unwrap();
        if status != "running" {
            break;
        }
        h.later(15_000);
    }
    // The harness configures no aq-git, so the renumbering is refused; its
    // completion is validated against the 2.10.0 contract and ends the run.
    assert_eq!(status, "refused");
    let runs = driver
        .inspect_runs(h.f.actor, Default::default())
        .await
        .unwrap();
    assert_eq!(runs.items[0].status, "completed");
    driver.stop().await.unwrap();
}

#[tokio::test]
async fn an_expired_unadmitted_publication_releases_its_result_for_a_fresh_run() {
    expired_unadmitted_delivery("branch.publish", "playbook_host_operations").await;
}

#[tokio::test]
async fn an_expired_unadmitted_read_releases_its_result_for_a_fresh_run() {
    expired_unadmitted_delivery("work.read", "playbook_effects").await;
}

async fn expired_unadmitted_delivery(command: &str, table: &str) {
    let h = delivery(false).await;
    let driver = publication_driver(&h).await;
    let pool = h.pool().await;
    let interrupt = format!(
        "CREATE FUNCTION interrupt_delivery_admission() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN IF NEW.command_name='{command}' THEN RAISE EXCEPTION 'interrupted admission'; END IF;
         RETURN NEW; END $$;
         CREATE TRIGGER interrupt_delivery_admission BEFORE INSERT ON {table}
         FOR EACH ROW EXECUTE FUNCTION interrupt_delivery_admission();"
    );
    sqlx::raw_sql(&interrupt).execute(&pool).await.unwrap();
    let mut blocked = None;
    for _ in 0..20 {
        driver.quantum().await.unwrap();
        let runs = driver
            .inspect_runs(h.f.actor, Default::default())
            .await
            .unwrap();
        blocked = runs.items.into_iter().find(|r| r.status == "blocked");
        if blocked.is_some() {
            break;
        }
    }
    let blocked = blocked.expect("the engine recorded the interrupted admission");
    let detail = driver
        .inspect_run_timeline(h.f.actor, blocked.id.clone(), Default::default())
        .await
        .unwrap();
    let original = detail
        .effects
        .items
        .into_iter()
        .find(|e| e.command == command)
        .unwrap();
    let deadline = original.deadline_at_ms.unwrap();
    assert_eq!(original.status, "unknown");
    let status = || {
        sqlx::query_scalar::<_, String>("SELECT status FROM playbook_effects WHERE intent_id=$1")
            .bind(&original.id)
            .fetch_optional(&pool)
    };
    assert_eq!(
        status().await.unwrap(),
        None,
        "admission rolled back atomically"
    );

    sqlx::query(&format!(
        "DROP TRIGGER interrupt_delivery_admission ON {table}"
    ))
    .execute(&pool)
    .await
    .unwrap();
    for _ in 0..4 {
        driver.quantum().await.unwrap();
    }
    assert!(h.clock() < deadline);
    assert_eq!(
        status().await.unwrap(),
        None,
        "a live deadline is kept open"
    );

    h.later((deadline - h.clock()).max(120_000) + 1);
    for _ in 0..20 {
        driver.quantum().await.unwrap();
    }
    assert_eq!(status().await.unwrap().as_deref(), Some("expired"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM playbook_host_operations WHERE intent_id=$1",
        )
        .bind(&original.id)
        .fetch_one(&pool)
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(DISTINCT run_id) FROM playbook_effects WHERE command_name=$1 AND status<>'expired'",
        )
        .bind(command)
        .fetch_one(&pool)
        .await
        .unwrap(),
        1,
        "only the fresh run admitted the interrupted command"
    );
    let runs = driver
        .inspect_runs(h.f.actor, Default::default())
        .await
        .unwrap();
    assert_eq!(runs.items.len(), 2);
    assert!(
        runs.items
            .iter()
            .any(|r| r.id == blocked.id && r.status == "cancelled")
    );
    assert!(
        runs.items
            .iter()
            .any(|r| r.id != blocked.id && r.status == "completed")
    );
    driver.stop().await.unwrap();
}

#[tokio::test]
async fn the_driver_resumes_an_admitted_return_after_restart_and_deadline() {
    use aq_playbook_authoring::{builtin, request};
    use aq_playbooks_compiler::draft;
    use aq_server::playbooks::driver::Driver;
    use std::{collections::BTreeMap, time::Duration};

    let h = delivery(false).await;
    h.service.retire_runtime(&h.runtime).await.unwrap();
    h.answers(Settled::Pending);
    let (task, pending) = h.stopped(h.scope.project_id, "failed");
    let source = builtin::delivery(false);
    let catalog = request::pinned_catalog(&source).unwrap();
    let mut draft_value: Value = serde_json::from_str(include_str!(
        "../../fixtures/delivery_reads_the_task.draft.json"
    ))
    .unwrap();
    let step = &mut draft_value["steps"]["hold"];
    step["op"]["command"] = json!("work.return");
    step["op"]["input"]["fields"]["update_from_main"] = json!({"op":"literal","value":false});
    step["edges"] = json!({"returned":"delivered", "refused":"failed"});
    let artifact = draft::seal(&draft::Workspace {
        markdown: "Return an already stopped result to the queue.".into(),
        record: request::engine_record(&source, "delivery-replay"),
        catalog: request::catalog_for(&source, &catalog).unwrap(),
        facts: BTreeMap::new(),
        draft: serde_json::from_value(draft_value).unwrap(),
    })
    .unwrap();
    let mut url = reqwest::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    url.set_path(h.f.db.options().get_database().unwrap());
    let factory = move || {
        use aq_playbook_host::{
            Error, postgres_client as pg, postgres_storage as store, protected,
        };
        let config: pg::Config = url.as_str().parse().unwrap();
        let client = config.connect(pg::NoTls).map_err(|_| Error::Unknown)?;
        let keys =
            store::ProtectionKeyring::new("test", BTreeMap::from([("test".into(), [9; 32])]))
                .unwrap();
        protected::storage(
            client,
            keys,
            Duration::from_secs(5),
            Duration::from_millis(500),
        )
    };
    let driver = Driver::start(h.service.clone(), Default::default(), factory.clone())
        .await
        .unwrap();
    driver.install(artifact.clone()).await.unwrap();
    driver
        .activate(source.binding, artifact.digest, h.grant, 1)
        .await
        .unwrap();
    for _ in 0..20 {
        driver.quantum().await.unwrap();
        if !h.settled().is_empty() {
            break;
        }
    }
    let pool = h.pool().await;
    let retained = || {
        sqlx::query_as::<_, (String, Uuid, String)>(
        "SELECT intent_id,operation_id,status FROM playbook_effects WHERE command_name='work.return'",
    ).fetch_one(&pool)
    };
    let (intent, operation, status) = retained().await.unwrap();
    assert_eq!(status, "pending");
    assert_eq!(h.decision(pending.result_id).await, None);
    driver.stop().await.unwrap();

    h.later(15_000);
    h.answers(Settled::Returned);
    let driver = Driver::start(h.service.clone(), Default::default(), factory)
        .await
        .unwrap();
    driver.recover().await.unwrap();
    for _ in 0..8 {
        driver.quantum().await.unwrap();
    }
    assert_eq!(
        retained().await.unwrap(),
        (intent, operation, "returned".into())
    );
    assert_eq!(h.decision(pending.result_id).await.unwrap().0, "returned");
    let returns: i64 =
        sqlx::query_scalar("SELECT returns::bigint FROM delivery_tasks WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(returns, 1);
    let runs = driver
        .inspect_runs(h.f.actor, Default::default())
        .await
        .unwrap();
    assert_eq!(runs.items.len(), 1);
    assert_eq!(runs.items[0].status, "completed");
    assert_eq!(h.settled(), vec![("policy".into(), pending.result_id); 2]);

    // A final receipt also survives losing the answer before the engine sees it.
    let (_, lost) = h.stopped(h.scope.project_id, "failed");
    driver.test_lose_next_host_reply("work.return");
    for _ in 0..20 {
        driver.quantum().await.unwrap();
        if h.decision(lost.result_id).await.is_some() {
            break;
        }
    }
    assert_eq!(h.decision(lost.result_id).await.unwrap().0, "returned");
    h.later(15_000);
    for _ in 0..8 {
        driver.quantum().await.unwrap();
    }
    let runs = driver
        .inspect_runs(h.f.actor, Default::default())
        .await
        .unwrap();
    assert_eq!(runs.items.len(), 2);
    assert!(runs.items.iter().all(|run| run.status == "completed"));
    assert_eq!(h.settled().len(), 3);

    // An admitted decision can wait for authority. It must never run on a revoked grant.
    h.answers(Settled::Pending);
    let (_, revoked) = h.stopped(h.scope.project_id, "failed");
    for _ in 0..20 {
        driver.quantum().await.unwrap();
        if h.settled()
            .iter()
            .any(|(_, result)| *result == revoked.result_id)
        {
            break;
        }
    }
    assert_eq!(h.settled().len(), 4);
    h.service.revoke(h.f.actor, h.grant).await.unwrap();
    h.answers(Settled::Returned);
    h.later(15_000);
    for _ in 0..8 {
        driver.quantum().await.unwrap();
    }
    assert_eq!(h.settled().len(), 4);
    assert_eq!(h.decision(revoked.result_id).await, None);

    h.service
        .grant(
            h.f.actor,
            Uuid::new_v4(),
            h.scope.clone(),
            h.clock() + 60_000,
        )
        .await
        .unwrap();
    for _ in 0..4 {
        driver.quantum().await.unwrap();
    }
    assert_eq!(
        h.settled().len(),
        4,
        "a general grant cannot resume a pending effect"
    );

    let operation: Uuid = sqlx::query_scalar(
        "SELECT operation_id FROM playbook_effects WHERE status='pending' AND receipt->>'result_id'=$1",
    )
    .bind(revoked.result_id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    use tower::ServiceExt;
    let driver = std::sync::Arc::new(driver);
    let app = aq_server::build_admin_router_with_playbooks(h.f.state.clone(), Some(driver.clone()));
    let approve =
        |grant: Uuid, op: Uuid| {
            app.clone().oneshot(
            axum::http::Request::post("/api/playbooks/grants")
                .header("x-aq-request", "1")
                .header("x-aq-dev-email", "owner@localhost")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(json!({
                    "grant_id": grant, "scope": h.scope, "expires_at_ms": h.clock() + 60_000,
                    "resume_delivery_operation_id": op
                }).to_string()))
                .unwrap(),
        )
        };
    let grant = Uuid::new_v4();
    assert_eq!(approve(grant, Uuid::new_v4()).await.unwrap().status(), 404);
    assert_eq!(approve(grant, operation).await.unwrap().status(), 200);
    assert_eq!(approve(grant, operation).await.unwrap().status(), 200);
    h.service.revoke(h.f.actor, grant).await.unwrap();
    for _ in 0..4 {
        driver.quantum().await.unwrap();
    }
    assert_eq!(
        h.settled().len(),
        4,
        "revoking the renewed grant fences the effect"
    );

    assert_eq!(
        approve(Uuid::new_v4(), operation).await.unwrap().status(),
        200
    );
    for _ in 0..8 {
        driver.quantum().await.unwrap();
    }
    assert_eq!(h.decision(revoked.result_id).await.unwrap().0, "returned");
    assert_eq!(h.settled().len(), 5);
    let (after, original): (String, Uuid) =
        sqlx::query_as("SELECT status,grant_id FROM playbook_effects WHERE operation_id=$1")
            .bind(operation)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((after.as_str(), original), ("returned", h.grant));
    driver.stop().await.unwrap();
}

#[tokio::test]
async fn work_return_sends_the_task_back_and_counts_each_result_once() {
    let h = delivery(false).await;
    h.answers(Settled::Returned);
    let (task, first) = h.stopped(h.scope.project_id, "success");
    assert_eq!(h.returns(task).await, 0);
    let mut input = back(task, first.result_id, "checks_failed");
    input["detail"] = json!("unit");
    let sent = h.run("return-1", "work.return", input.clone()).await;
    assert_eq!(sent, empty("returned"));
    assert_eq!(
        h.settled(),
        [("checks_failed".to_string(), first.result_id)]
    );
    assert_eq!(h.returns(task).await, 1);
    // What the next attempt is told: the reason, the detail and whether to update from main.
    let decided = h.decision(first.result_id).await.unwrap();
    assert_eq!(decided, returned_for("checks_failed", Some("unit"), false));
    // A replay, and another run's return of the same result, count nothing more.
    assert_eq!(h.run("return-1", "work.return", input.clone()).await, sent);
    assert_eq!(h.run("return-2", "work.return", input).await, sent);
    assert_eq!(h.returns(task).await, 1);
    assert_eq!(h.settled().len(), 1);
    // A returned result is not completed afterwards.
    let late = h.run("late", "work.complete", decide(task, first.result_id));
    assert_eq!(late.await, refused("stale_result"));
    // The next attempt's result goes back on a conflict, updated from main.
    let next = h.next_result(task);
    let mut conflict = back(task, next, "merge_conflict");
    conflict["update_from_main"] = json!(true);
    let sent = h.run("return-3", "work.return", conflict).await;
    assert_eq!(sent, empty("returned"));
    assert_eq!(h.returns(task).await, 2);
    let decided = h.decision(next).await.unwrap();
    assert_eq!(decided, returned_for("merge_conflict", None, true));
    // A refused current return holds for the owner and counts no return.
    let third = h.next_result(task);
    h.answers(Settled::Stale);
    let fenced = h.run("return-4", "work.return", back(task, third, "policy"));
    assert_eq!(fenced.await, refused("stale_result"));
    let stale = back(task, next, "policy");
    assert_eq!(
        h.run("return-5", "work.return", stale).await,
        refused("stale_result")
    );
    assert_eq!(h.returns(task).await, 2);
    assert_eq!(h.decision(third).await, Some(held_for("policy")));
    let receipt = h.refused_return_receipt("return-4").await;
    assert_eq!(
        receipt["return_hold"]["wake_condition"],
        "owner task.retry authorized"
    );
    assert_eq!(
        h.refused_return_receipt("return-5").await,
        json!({"reason":"stale_result"})
    );
}

#[tokio::test]
async fn work_hold_holds_a_result_until_a_later_decision() {
    let h = delivery(false).await;
    h.activated().await;
    let (task, p) = h.stopped(h.scope.project_id, "failed");
    assert_eq!(h.asked().await, 1);
    let held = h.run(
        "hold-1",
        "work.hold",
        hold(task, p.result_id, "returns_exhausted"),
    );
    assert_eq!(held.await, empty("held"));
    // Holding settles nothing and tells nobody; the result is not announced again.
    assert!(h.settled().is_empty());
    let decided = h.decision(p.result_id).await.unwrap();
    assert_eq!(decided, held_for("returns_exhausted"));
    h.later(10_000_000);
    assert_eq!(h.asked().await, 0);
    // A second hold keeps the first.
    let again = h.run("hold-2", "work.hold", hold(task, p.result_id, "policy"));
    assert_eq!(again.await, empty("held"));
    assert_eq!(h.decision(p.result_id).await, Some(decided));
    // A later decision ends the hold.
    h.answers(Settled::Returned);
    let input = back(task, p.result_id, "policy");
    assert_eq!(
        h.run("return", "work.return", input).await,
        empty("returned")
    );
    assert_eq!(h.returns(task).await, 1);
    assert_eq!(h.decision(p.result_id).await.unwrap().0, "returned");
    // A hold after a final decision changes nothing.
    let late = h.intent("hold-3", "work.hold", hold(task, p.result_id, "policy"));
    assert!(matches!(h.try_run(&late).await, Err(Error::Conflict)));
    assert_eq!(h.decision(p.result_id).await.unwrap().0, "returned");
    // A stale result must never produce a held receipt.
    let (other, earlier) = h.stopped(h.scope.project_id, "success");
    h.next_result(other);
    let stale = h.intent(
        "hold-4",
        "work.hold",
        hold(other, earlier.result_id, "policy"),
    );
    assert!(matches!(h.try_run(&stale).await, Err(Error::Conflict)));
    assert_eq!(h.decision(earlier.result_id).await, None);
    // A task or result that does not exist is an invalid request.
    for input in [
        hold(Uuid::new_v4(), p.result_id, "policy"),
        hold(task, Uuid::new_v4(), "policy"),
    ] {
        let intent = h.intent(&format!("hold-{}", Uuid::new_v4()), "work.hold", input);
        assert!(matches!(h.try_run(&intent).await, Err(Error::Invalid)));
    }
}

#[tokio::test]
async fn extended_hold_does_not_hide_unattended_work_and_expires_at_its_deadline() {
    let h = delivery(false).await;
    h.activated().await;
    let project = h.scope.project_id;
    let (task, p) = h.stopped(project, "failed");
    let (other, q) = h.stopped(project, "failed");
    h.asked().await;
    for (id, task, report) in [
        ("hold-x", task, p.result_id),
        ("hold-y", other, q.result_id),
    ] {
        assert_eq!(
            h.run(id, "work.hold", hold(task, report, "checks_failed"))
                .await,
            empty("held")
        );
    }
    let pool = h.pool().await;
    let interval = aq_role_settings::delivery_limits(&pool)
        .await
        .unwrap()
        .0
        .hold_followup_interval_ms as i64;
    sqlx::query("INSERT INTO task_hold_extensions
       (attempt_id,operation_id,project_id,task_id,result_id,actor,reason,next_action,recorded_at_ms,expires_at_ms)
       SELECT $1,$2,$3,task_id,result_id,'{}','diagnosis','reproduce',decided_at_ms,decided_at_ms+$4 FROM delivery_decisions WHERE result_id=$5")
        .bind(p.attempt_id).bind(Uuid::new_v4()).bind(project).bind(2*interval).bind(p.result_id)
        .execute(&pool).await.unwrap();
    h.answers(Settled::Returned);
    h.later(interval);
    h.asked().await;
    assert_eq!(h.settled(), [("hold_expired".to_owned(), q.result_id)]);
    h.later(interval - 1);
    h.asked().await;
    assert_eq!(h.settled().len(), 1);
    h.later(1);
    h.asked().await;
    assert_eq!(
        h.settled().last(),
        Some(&("hold_expired".to_owned(), p.result_id))
    );
}

#[tokio::test]
async fn a_hold_expires_and_its_task_returns_to_an_agent_on_current_main() {
    let h = delivery(false).await;
    h.activated().await;
    let (task, p) = h.stopped(h.scope.project_id, "failed");
    assert_eq!(h.asked().await, 1);
    let held = h.run(
        "hold-1",
        "work.hold",
        hold(task, p.result_id, "checks_failed"),
    );
    assert_eq!(held.await, empty("held"));
    h.answers(Settled::Returned);
    let (limits, _) = aq_role_settings::delivery_limits(&h.pool().await)
        .await
        .unwrap();
    // Inside the interval the hold stays.
    h.later(limits.hold_followup_interval_ms as i64 - 1);
    h.asked().await;
    assert!(h.settled().is_empty());
    // A task whose pull request was merged outside delivery is not sent back.
    *h.settle.merged.lock().unwrap() = true;
    h.later(1);
    h.asked().await;
    assert!(h.settled().is_empty());
    *h.settle.merged.lock().unwrap() = false;
    h.asked().await;
    assert_eq!(h.settled(), [("hold_expired".to_owned(), p.result_id)]);
    assert_eq!(
        h.decision(p.result_id).await.unwrap(),
        returned_for("hold_expired", None, true)
    );
    let returns: i32 = sqlx::query_scalar("SELECT returns FROM delivery_tasks WHERE task_id=$1")
        .bind(task)
        .fetch_one(&h.pool().await)
        .await
        .unwrap();
    assert_eq!(returns, 1);
}

/// A result held for `reason` and the delivery limits (the live 30-minute interval),
/// with the hold watch begun now.
async fn held_and_watched(
    h: &D,
    reason: &str,
) -> (Uuid, aq_role_settings::delivery::DeliveryLimits) {
    h.limits(aq_role_settings::delivery::DeliveryLimits {
        hold_followup_interval_ms: 1_800_000,
        ..Default::default()
    })
    .await;
    h.activated().await;
    let (task, p) = h.stopped(h.scope.project_id, "failed");
    assert_eq!(h.asked().await, 1);
    let held = h.run("hold-1", "work.hold", hold(task, p.result_id, reason));
    assert_eq!(held.await, empty("held"));
    h.answers(Settled::Returned);
    let (limits, _) = aq_role_settings::delivery_limits(&h.pool().await)
        .await
        .unwrap();
    (p.result_id, limits)
}

// Task dfef977f: deploys every 15 to 20 minutes kept restarting the 30-minute watch.
#[tokio::test]
async fn a_short_restart_continues_the_hold_watch() {
    let mut h = delivery(false).await;
    let (result, limits) = held_and_watched(&h, "checks_failed").await;
    let (after, gap) = (
        limits.hold_followup_interval_ms as i64,
        limits.hold_watch_restart_gap_ms as i64,
    );
    let watched = h.clock();
    h.later(after / 2);
    h.asked().await;
    // A deploy: the server is back within the gap and continues its watch.
    h.service = h.service.clone().restarted();
    h.later(gap);
    h.asked().await;
    assert!(h.settled().is_empty());
    h.later(watched + after - 1 - h.clock());
    h.asked().await;
    assert!(h.settled().is_empty(), "only a whole interval ends a hold");
    h.later(1);
    h.asked().await;
    assert_eq!(h.settled(), [("hold_expired".to_owned(), result)]);
    // Stopped attempts' holds are released on the same watch.
    let released = h.settle.released.lock().unwrap().clone();
    assert_eq!(released, [watched]);
}

#[tokio::test]
async fn an_outage_longer_than_the_gap_starts_a_new_hold_watch() {
    let mut h = delivery(false).await;
    let (result, limits) = held_and_watched(&h, "checks_failed").await;
    let (after, gap) = (
        limits.hold_followup_interval_ms as i64,
        limits.hold_watch_restart_gap_ms as i64,
    );
    h.later(after / 2);
    h.asked().await;
    // An outage: the server is back after longer than the gap.
    h.service = h.service.clone().restarted();
    h.later(gap + 1);
    let back = h.clock();
    h.asked().await;
    h.later(after - 1);
    h.asked().await;
    assert!(
        h.settled().is_empty(),
        "the new watch has not lasted an interval"
    );
    assert!(h.settle.released.lock().unwrap().is_empty());
    h.later(1);
    h.asked().await;
    assert_eq!(h.settled(), [("hold_expired".to_owned(), result)]);
    assert_eq!(*h.settle.released.lock().unwrap(), [back]);
}

// Task 0890c907: after the 2026-12-10 outage and deploy, a `policy` hold and a
// `returns_exhausted` hold expired into new attempts half an hour after the restart,
// with no retry. Such a hold is ended only by an explicit command, however many
// restarts and intervals pass.
#[tokio::test]
async fn an_owner_gated_hold_survives_restarts_and_never_returns_its_task() {
    for (reason, legacy_dequeue) in [
        ("policy", false),
        ("returns_exhausted", false),
        ("supervisor_dequeued", false),
        ("delivery_result_not_deliverable", false),
        ("actorless_lineage", false),
        ("owner_draft", false),
        ("not_mergeable", false),
        ("not_mergeable", true),
    ] {
        let mut h = delivery(false).await;
        let (result, limits) = held_and_watched(&h, "policy").await;
        let pool = h.pool().await;
        let (task, held_since): (Uuid, i64) = sqlx::query_as(
            "SELECT task_id,decided_at_ms FROM delivery_decisions WHERE result_id=$1",
        )
        .bind(result)
        .fetch_one(&pool)
        .await
        .unwrap();
        // Settlement and dequeue paths record internal reasons that the pinned
        // work.hold catalog does not accept. Model their persisted decision;
        // later playbook observations still use the catalog's policy reason.
        sqlx::query("UPDATE delivery_decisions SET reason=$2 WHERE result_id=$1")
            .bind(result)
            .bind(reason)
            .execute(&pool)
            .await
            .unwrap();
        if legacy_dequeue {
            let operation = Uuid::new_v4();
            sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms) VALUES($1,$2,1,$3,'pull_request.merge',$4,0,$5,'not_mergeable','{}',$6,$6)")
                .bind(operation).bind(h.service.namespace.namespace_id).bind(operation.to_string())
                .bind(task.to_string())
                .bind(json!({"result_ready":{"result_id":result},"pull_request_intervention":"dequeue"}))
                .bind(held_since).execute(&pool).await.unwrap();
        }
        let (after, gap) = (
            limits.hold_followup_interval_ms as i64,
            limits.hold_watch_restart_gap_ms as i64,
        );
        // A deploy within the gap, then an outage longer than it, each followed by
        // the server (and its workers) watching for several whole intervals.
        for away in [gap, gap + 1, 5 * 60 * 60 * 1000] {
            h.service = h.service.clone().restarted();
            h.later(away);
            h.asked().await;
            for _ in 0..3 {
                h.later(after);
                h.asked().await;
                // A later playbook run may observe the same held result again.
                // Neither that observation nor the expiry sweep restarts its timer.
                let id = format!("hold-again-{}", h.clock());
                let held = h.run(&id, "work.hold", hold(task, result, "policy"));
                assert_eq!(held.await, empty("held"));
                let decided_at: i64 = sqlx::query_scalar(
                    "SELECT decided_at_ms FROM delivery_decisions WHERE result_id=$1",
                )
                .bind(result)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(decided_at, held_since, "{reason}: hold start changed");
            }
        }
        assert!(h.settled().is_empty(), "{reason}: nothing was sent back");
        assert_eq!(
            h.decision(result).await,
            Some(held_for(reason)),
            "{reason}: the hold is still recorded"
        );
        // The explicit command still ends it.
        let sent = h.run("return", "work.return", back(task, result, "policy"));
        assert_eq!(sent.await, empty("returned"), "{reason}");
        assert_eq!(h.settled(), [("policy".to_owned(), result)]);
    }
}

#[tokio::test]
async fn a_stale_hold_and_its_notification_cannot_act_on_a_same_head_replacement() {
    let h = delivery(false).await;
    let (task, original) = h.stopped(h.scope.project_id, "success");
    let run = h.event_run(task).await;
    let identity = original.result_id.to_string();
    let input = hold(task, original.result_id, "policy");
    let hold_intent = in_run(h.intent("event-hold", "work.hold", input), &run);
    let input = notice(original.project_id, &identity, "stale hold");
    let notice = in_run(h.intent("event-notice", "supervisor.notify", input), &run);
    assert!(matches!(h.try_run(&notice).await, Err(Error::Conflict)));
    assert_eq!(h.try_run(&hold_intent).await.unwrap(), empty("held"));

    h.supersede_report(task);
    assert_eq!(h.try_run(&hold_intent).await.unwrap(), empty("held"));
    assert!(matches!(h.try_run(&notice).await, Err(Error::Conflict)));
    assert_eq!(h.messages("stale hold").await, 0);
}

#[tokio::test]
async fn held_result_notice_identifies_the_work_that_needs_attention() {
    let h = delivery(false).await;
    let (task, original) = h.stopped(h.scope.project_id, "failed");
    let run = h.event_run(task).await;
    let input = hold(task, original.result_id, "policy");
    let hold_intent = in_run(h.intent("hold", "work.hold", input), &run);
    assert_eq!(h.try_run(&hold_intent).await.unwrap(), empty("held"));
    let identity = original.result_id.to_string();
    let input = notice(
        original.project_id,
        &identity,
        "Delivery requires attention.",
    );
    let notice = in_run(h.intent("notify", "supervisor.notify", input), &run);
    assert_eq!(h.try_run(&notice).await.unwrap(), empty("sent"));
    let body: String = sqlx::query_scalar("SELECT m.body FROM mailbox_messages m JOIN delivery_notifications n USING(message_id) WHERE n.project_id=$1")
        .bind(original.project_id).fetch_one(&h.pool().await).await.unwrap();
    for id in [
        original.project_id,
        task,
        original.attempt_id,
        original.result_id,
    ] {
        assert!(body.contains(&id.to_string()), "{body}");
    }
    assert!(body.contains("policy") && body.contains("Delivery requires attention."));
    assert_eq!(body.matches("task.hold.extend").count(), 1);
    assert!(body.contains("Own resolution") && body.contains("next_action"));
    assert!(body.contains("Recorded outcome: failed.") && body.contains("task.work"));
    assert!(
        body.contains(&format!("Retained head: {}", "a".repeat(40)))
            && body.contains("task.history")
    );
}

#[tokio::test]
async fn supervisor_notify_tells_the_projects_supervisor_once_per_identity() {
    let h = delivery(false).await;
    let own = h.scope.project_id;
    let text = format!("Held after three returns ({})", Uuid::new_v4());
    let sent = h.run(
        "notify-1",
        "supervisor.notify",
        notice(own, "result-1", &text),
    );
    assert_eq!(sent.await, empty("sent"));
    assert_eq!(h.messages(&text).await, 1);
    // A replay of the intent sends nothing more.
    let replay = h.run(
        "notify-1",
        "supervisor.notify",
        notice(own, "result-1", &text),
    );
    assert_eq!(replay.await, empty("sent"));
    // Another call with the same identity, whatever its text, sends nothing.
    let other = format!("Another sentence ({})", Uuid::new_v4());
    let duplicate = h.run(
        "notify-2",
        "supervisor.notify",
        notice(own, "result-1", &other),
    );
    assert_eq!(duplicate.await, empty("duplicate"));
    assert_eq!((h.messages(&text).await, h.messages(&other).await), (1, 0));
    // Another identity is another message.
    let next = h.run(
        "notify-3",
        "supervisor.notify",
        notice(own, "result-2", &text),
    );
    assert_eq!(next.await, empty("sent"));
    assert_eq!(h.messages(&text).await, 2);
    // Long-running supervisors: the notices are in the supervisors' inboxes,
    // and none is in a conversation the owner reads.

    {
        let pool = h.pool().await;
        let placed = |column: &str| {
            let sql = format!(
                "SELECT count(*) FROM mailbox_messages m JOIN supervisor_conversation_ids i ON i.{column}=m.thread_id WHERE m.body=$1"
            );
            let pool = pool.clone();
            let text = text.clone();
            async move {
                let query = sqlx::query_scalar::<_, i64>(&sql).bind(text);
                query.fetch_one(&pool).await.unwrap()
            }
        };
        assert_eq!(placed("inbox_id").await, 2);
        assert_eq!(placed("conversation_id").await, 0);
    }
    // Another project is not this namespace's to address.
    let foreign = notice(h.other_project, "result-1", &text);
    let intent = h.intent("notify-4", "supervisor.notify", foreign);
    assert!(matches!(h.try_run(&intent).await, Err(Error::Forbidden)));
    assert_eq!(h.messages(&text).await, 2);
}

#[tokio::test]
async fn supervisor_notify_is_once_per_identity_in_each_project() {
    let h = delivery(true).await;
    let text = format!("Held ({})", Uuid::new_v4());
    for (id, project) in [("own", h.scope.project_id), ("other", h.other_project)] {
        let input = notice(project, "result-1", &text);
        let sent = h.run(id, "supervisor.notify", input).await;
        assert_eq!(sent, empty("sent"));
    }
    assert_eq!(h.messages(&text).await, 2);
    // A project the server does not run is refused even with installation routing.
    let input = notice(Uuid::new_v4(), "x", &text);
    let intent = h.intent("unbound", "supervisor.notify", input);
    assert!(matches!(h.try_run(&intent).await, Err(Error::Forbidden)));
}

/// A queued run can reach work.return after its newest attempt was cancelled.
/// The earlier publication remains known, but this run names the failed head.
#[tokio::test]
async fn refused_return_records_one_owner_decision_and_stops_result_ready_dispatch() {
    for prior_hold in [None, Some("not_mergeable")] {
        let h = delivery(false).await;
        h.activated().await;
        let (task, published) = h.stopped(h.scope.project_id, "success");
        h.pull_request(task, "passed", json!([])).await;
        let failed = h.next_result(task);
        let attempt = {
            let mut latest = h.port.latest.lock().unwrap();
            let latest = latest.get_mut(&task).unwrap();
            latest.outcome = "failed".into();
            latest.attempt_id
        };
        {
            let mut pending = h.port.pending.lock().unwrap();
            pending[0].result_id = failed;
            pending[0].attempt_id = attempt;
        }
        assert_eq!(h.asked().await, 1, "the failed head was initially eligible");
        // The settlement port's Stale verdict covers revoked/cancelled attempts.
        h.answers(Settled::Stale);
        assert_ne!(failed, published.result_id);
        if let Some(reason) = prior_hold {
            sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held',$3,$4)")
            .bind(failed).bind(task).bind(reason).bind(h.clock()).execute(&h.pool().await).await.unwrap();
        }
        let input = back(task, failed, "policy");
        let mut intent = h.intent("cancelled-return", "work.return", input);
        intent.run = h.event_run(task).await;
        h.acknowledge_ready(Some(std::slice::from_ref(&intent.run)), true)
            .await;
        assert_eq!(h.try_run(&intent).await.unwrap(), refused("stale_result"));
        let decision = held_for("policy");
        assert_eq!(h.decision(failed).await, Some(decision.clone()));
        let receipt = h.refused_return_receipt(&intent.id).await;
        assert_eq!(
            receipt,
            json!({
                "reason": "stale_result",
                "return_hold": {
                    "task_id": task,
                    "result_id": failed,
                    "owner_user_id": h.service.namespace.owner_user_id,
                    "wake_condition": "owner task.retry authorized",
                }
            })
        );
        assert_eq!(
            h.service.host_retained(h.grant, 1, &intent).await.unwrap(),
            Some(refused("stale_result"))
        );
        // The engine archived the refused run. It no longer owns the event;
        // only the recorded decision can stop another two-minute dispatch.
        sqlx::raw_sql("CREATE SCHEMA IF NOT EXISTS aq_playbooks; CREATE TABLE IF NOT EXISTS aq_playbooks.run_history(namespace text,kind text,item_key text,run_id text,root_id text,sequence bigint,finished_at_ms bigint,public_value jsonb,PRIMARY KEY(namespace,kind,item_key))")
            .execute(&h.pool().await).await.unwrap();
        sqlx::query("INSERT INTO aq_playbooks.run_history VALUES($1,'runs',$2,$2,$2,0,$3,$4)")
            .bind(format!("aq/{}/1", h.service.namespace.namespace_id))
            .bind(&intent.run)
            .bind(h.clock())
            .bind(json!({"status":{"kind":"completed","outcome":"superseded"}}))
            .execute(&h.pool().await)
            .await
            .unwrap();
        let finished: bool = sqlx::query_scalar("SELECT playbook_run_finished($1,1,$2)")
            .bind(h.service.namespace.namespace_id)
            .bind(&intent.run)
            .fetch_one(&h.pool().await)
            .await
            .unwrap();
        assert!(finished, "an in-flight event must not mask redispatch");
        for _ in 0..3 {
            h.later(120_000);
            assert_eq!(h.asked().await, 0);
            assert_eq!(h.try_run(&intent).await.unwrap(), refused("stale_result"));
            assert_eq!(h.decision(failed).await, Some(decision.clone()));
        }
        assert!(
            h.events().await.is_empty(),
            "no repeated result-ready event"
        );
        assert_eq!(h.settled(), [("policy".into(), failed)]);
        assert_eq!(h.refused_return_receipt(&intent.id).await, receipt);
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM delivery_decisions WHERE task_id=$1")
                .bind(task)
                .fetch_one(&h.pool().await)
                .await
                .unwrap();
        assert_eq!(count, 1);
        assert_eq!(h.returns(task).await, 0);
    }
}

#[tokio::test]
async fn refused_return_preserves_an_existing_owner_gate() {
    let h = delivery(false).await;
    let (task, pending) = h.stopped(h.scope.project_id, "failed");
    let reason = aq_playbook_domain::delivery_decisions::OWNER_DRAFT;
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held',$3,$4)")
        .bind(pending.result_id).bind(task).bind(reason).bind(h.clock()).execute(&h.pool().await).await.unwrap();
    let before = h.decision(pending.result_id).await;
    h.answers(Settled::Stale);
    assert_eq!(
        h.run(
            "owner-gated-return",
            "work.return",
            back(task, pending.result_id, "policy")
        )
        .await,
        refused("stale_result")
    );
    assert_eq!(h.decision(pending.result_id).await, before);
    assert_eq!(
        h.refused_return_receipt("owner-gated-return").await,
        json!({"reason": "stale_result"})
    );
}
