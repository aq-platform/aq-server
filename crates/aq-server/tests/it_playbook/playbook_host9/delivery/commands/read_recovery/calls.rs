//! A result-ready parent forwards its input through ordinary waiting calls.
//! Only the leaf invokes the delivery command. A failed call takes the
//! parent's policy-hold path.
use super::*;
use aq_playbook_host::{
    model::Artifact,
    runner::{Authority, Engine, MemoryStorage},
};

const READ_AND_HOLD: &str = include_str!("../../../../fixtures/delivery_reads_the_task.draft.json");
const COMMANDS: &[&str] = &[
    "branch.publish",
    "pull_request.open",
    "pull_request.await_checks",
    "pull_request.merge",
    "branch.renumber_migrations",
    "work.hold",
    "work.return",
    "work.complete",
];

fn family(command: &str, depth: usize) -> Vec<Artifact> {
    let source = builtin::delivery(false);
    let catalog = request::pinned_catalog(&source).unwrap();
    let mut artifacts = Vec::new();
    for level in (0..=depth).rev() {
        let mut record = request::engine_record(&source, "delivery-calls");
        let mut value: Value = serde_json::from_str(READ_AND_HOLD).unwrap();
        if level != 0 {
            record = draft::child_record(&record, &format!("level{level}"));
            value["triggers"] = json!([]);
        }
        if let Some(child) = artifacts.last() {
            record
                .callables
                .insert("next".into(), draft::callable(child));
            value["entries"]["main"]["start"] = json!("call");
            let steps = value["steps"].as_object_mut().unwrap();
            steps.remove("read");
            steps.insert(
                "call".into(),
                json!({
                    "op":{"kind":"call","dependency":"next","entry":"main","mode":"wait",
                          "bind":"answer","input":{"op":"ref","root":"input","path":[]}},
                    "edges":{"delivered":"delivered","failed":"hold","cancelled":"failed"},
                    "on_error":"failed"
                }),
            );
            steps.get_mut("hold").unwrap()["edges"]["held"] = json!("failed");
        } else if command == "work.read" {
            value["steps"].as_object_mut().unwrap().remove("hold");
            value["steps"]["read"]["edges"]["observed"] = json!("delivered");
        } else {
            value["entries"]["main"]["start"] = json!("hold");
            value["steps"].as_object_mut().unwrap().remove("read");
            let fields = &mut value["steps"]["hold"]["op"]["input"]["fields"];
            let mut args = json!({"task":fields["task"]});
            match command {
                "pull_request.await_checks" => {
                    args["deadline_ms"] = json!({"op":"literal","value":5000})
                }
                "pull_request.merge" => {
                    args["method"] = json!({"op":"literal","value":"merge"});
                    args["expected_head_sha"] = json!({"op":"literal","value":oid('a')});
                }
                "work.complete" => args["result_id"] = fields["result_id"].clone(),
                "work.hold" => args = fields.clone(),
                "work.return" => {
                    args = fields.clone();
                    args["update_from_main"] = json!({"op":"literal","value":false});
                }
                _ => {}
            }
            *fields = args;
            let step = &mut value["steps"]["hold"];
            step["op"]["command"] = json!(command);
            step["edges"] = catalog.commands[command]
                .outcomes
                .keys()
                .map(|outcome| {
                    let to = match outcome.as_str() {
                        "accepted" | "held" | "returned" | "completed" => "delivered",
                        _ => "failed",
                    };
                    (outcome.clone(), json!(to))
                })
                .collect();
        }
        artifacts.push(
            draft::seal(&draft::Workspace {
                markdown: source.purpose.clone(),
                record,
                catalog: request::catalog_for(&source, &catalog).unwrap(),
                facts: BTreeMap::new(),
                draft: serde_json::from_value(value).unwrap(),
            })
            .unwrap(),
        );
    }
    artifacts
}

#[test]
fn delivery_calls_inherit_the_grant_and_require_the_leaf_capability() {
    for command in COMMANDS {
        let engine = Engine::new(MemoryStorage::default(), "calls", "owner").unwrap();
        let mut authority = Authority {
            actor: "owner".into(),
            scope: "project".into(),
            capabilities: host10_capabilities(),
        };
        for artifact in family(command, 2) {
            let binding = artifact.content.playbook.id.clone();
            let digest = artifact.digest.clone();
            engine.install(artifact).unwrap();
            engine
                .activate(&binding, &digest, authority.clone())
                .unwrap();
        }
        let input = json!({"task":"task", "project":"project", "result":"report", "version":3});
        let mut run = engine
            .admit("aq.delivery", "main", input.clone(), authority.clone(), 1)
            .unwrap();
        for _ in 0..2 {
            engine.advance(&run, 1).unwrap();
            let state = engine.snapshot().unwrap();
            run = state.runs[&run].children[0].clone();
            assert_eq!(state.runs[&run].authority, authority);
        }
        engine.advance(&run, 1).unwrap();
        let state = engine.snapshot().unwrap();
        let intent = state.intents.values().next().unwrap();
        assert_eq!(intent.command.name, *command);
        assert_eq!(intent.run, run);
        assert_eq!(intent.input["task"], "task");
        if command.starts_with("work.") {
            assert_eq!(intent.input["result_id"], "report");
        }
        assert!(authority.capabilities.remove(*command));
        assert!(
            engine
                .admit("aq.delivery", "main", input, authority, 1)
                .is_err()
        );
    }
}

async fn install(h: &D, driver: &Driver, command: &str, depth: usize) -> u64 {
    let mut active = Value::Null;
    for artifact in family(command, depth) {
        let binding = artifact.content.playbook.id.clone();
        let digest = artifact.digest.clone();
        driver.install(artifact).await.unwrap();
        active = driver.activate(binding, digest, h.grant, 1).await.unwrap();
    }
    active["revision"].as_u64().unwrap()
}

async fn automatic(h: &D, driver: &Driver, command: &str, depth: usize) {
    if !cfg!(feature = "scoped_playbooks") {
        install(h, driver, command, depth).await;
        return;
    }
    for artifact in family(command, depth) {
        let mut source = builtin::delivery(false);
        source.binding = artifact.content.playbook.id.clone();
        source.id = source.binding.trim_start_matches("aq.").into();
        save(h, source, &artifact).await;
    }
}

async fn manual(h: &D, driver: &Driver, p: Pending, revision: u64) -> String {
    let prepared = driver.service.prepare(h.f.actor, PrepareRequest {
        request_id: Uuid::new_v4(), grant_id: h.grant, grant_revision: 1,
        binding: "aq.delivery".into(), expected_activation_revision: revision,
        entry: "main".into(),
        input: json!({"task":p.task_id,"project":p.project_id,"result":p.result_id,"version":3}),
    }).await.unwrap();
    driver
        .admission(h.f.actor, prepared.request_id, false)
        .await
        .unwrap()
        .receipt
        .unwrap()
        .run_id
}

async fn recorded(
    h: &D,
    driver: &Driver,
    command: &str,
    task: Uuid,
) -> (String, String, Option<Value>) {
    let pool = h.pool().await;
    for _ in 0..20 {
        driver.quantum().await.unwrap();
        let rows = sqlx::query_as(
            "SELECT e.run_id,e.status,o.request FROM playbook_effects e
             LEFT JOIN playbook_host_operations o USING(namespace_id,generation,intent_id)
             WHERE e.command_name=$1 AND (o.subject_id=$2 OR o.operation_id IS NULL)",
        )
        .bind(command)
        .bind(task.to_string())
        .fetch_all(&pool)
        .await
        .unwrap();
        if !rows.is_empty() {
            assert_eq!(rows.len(), 1, "{command}");
            return rows.into_iter().next().unwrap();
        }
    }
    panic!("no effect for {command}");
}

#[tokio::test]
async fn publication_is_recorded_from_parent_child_grandchild_and_manual_runs() {
    let (h, _) = harness().await;
    let driver = open_driver(&h).await;
    for (depth, by_hand) in [(0, false), (1, false), (2, false), (0, true)] {
        let (task, p) = h.stopped(h.scope.project_id, "success");
        let root = if by_hand {
            let revision = install(&h, &driver, "branch.publish", depth).await;
            h.port.pending.lock().unwrap().clear();
            Some(manual(&h, &driver, p, revision).await)
        } else {
            automatic(&h, &driver, "branch.publish", depth).await;
            None
        };
        let (run, status, request) = recorded(&h, &driver, "branch.publish", task).await;
        h.port.pending.lock().unwrap().clear();
        let request = request.unwrap();
        assert_eq!(status, "accepted");
        assert_eq!(
            request["result_ready"],
            json!({"task_id":task,"project_id":p.project_id,
            "attempt_id":p.attempt_id,"result_id":p.result_id,"version":3})
        );
        assert_eq!(request["result_head"], oid('a'));
        let runs = driver
            .inspect_runs(h.f.actor, Default::default())
            .await
            .unwrap()
            .items;
        let mut caller = run;
        for _ in 0..depth {
            let child = runs.iter().find(|r| r.id == caller).unwrap();
            caller = child.parent.clone().unwrap();
        }
        match root {
            Some(root) => assert_eq!(caller, root),
            None => assert!(caller.starts_with("event-")),
        }
    }
    driver.stop().await.unwrap();
}

#[tokio::test]
async fn child_delivery_commands_use_the_result_they_name_or_resolve() {
    let (h, _) = harness().await;
    let driver = open_driver(&h).await;
    for &command in &COMMANDS[1..] {
        let revision = install(&h, &driver, command, 1).await;
        let (task, p) = h.stopped(h.scope.project_id, "success");
        h.port.pending.lock().unwrap().clear();
        if command == "pull_request.merge" {
            h.pull_request(task, "passed", json!([])).await;
        }
        *h.settle.answer.lock().unwrap() = if command == "work.return" {
            Settled::Returned
        } else {
            Settled::Completed
        };
        let root = manual(&h, &driver, p, revision).await;
        let (run, status, request) = recorded(&h, &driver, command, task).await;
        assert_ne!(run, root);
        match command {
            "work.hold" => assert_eq!(status, "held"),
            "work.return" => assert_eq!(status, "returned"),
            "work.complete" => assert_eq!(status, "completed"),
            _ => {
                assert_eq!(status, "accepted", "{command}");
                assert_eq!(
                    request.unwrap()["result_ready"]["result_id"],
                    json!(p.result_id)
                );
            }
        }
    }
    driver.stop().await.unwrap();
}

#[tokio::test]
async fn parent_policy_hold_records_the_child_host_refusal() {
    let (h, _) = harness().await;
    let driver = open_driver(&h).await;
    automatic(&h, &driver, "work.read", 1).await;
    let (task, p) = h.stopped(h.scope.project_id, "success");
    *h.routing.unavailable.lock().unwrap() = true;
    let (run, status, _) = recorded(&h, &driver, "work.hold", task).await;
    assert!(run.starts_with("event-"));
    assert_eq!(status, "held");
    let held: (String, String) = sqlx::query_as(
        "SELECT reason,detail FROM delivery_decisions WHERE result_id=$1 AND decision='held'",
    )
    .bind(p.result_id)
    .fetch_one(&h.pool().await)
    .await
    .unwrap();
    assert_eq!(
        held,
        (
            "policy".into(),
            "command=work.read class=unavailable code=capacity_exhausted".into()
        )
    );
    driver.stop().await.unwrap();
}

#[tokio::test]
async fn a_child_cannot_complete_a_superseded_report() {
    let (h, _) = harness().await;
    let driver = open_driver(&h).await;
    let revision = install(&h, &driver, "work.complete", 1).await;
    let (task, p) = h.stopped(h.scope.project_id, "success");
    h.port.pending.lock().unwrap().clear();
    h.supersede_report(task);
    let root = manual(&h, &driver, p, revision).await;
    let (run, status, _) = recorded(&h, &driver, "work.complete", task).await;
    assert_ne!(run, root);
    assert_eq!(status, "refused");
    let reason: String = sqlx::query_scalar(
        "SELECT receipt->>'reason' FROM playbook_effects WHERE command_name='work.complete'",
    )
    .fetch_one(&h.pool().await)
    .await
    .unwrap();
    assert_eq!(reason, "stale_result");
    assert!(h.settle.calls.lock().unwrap().is_empty());
    driver.stop().await.unwrap();
}

#[tokio::test]
async fn a_replacement_at_the_same_head_makes_the_named_report_stale() {
    use aq_playbook_domain::delivery_decisions::{Named, named};
    let port = Port::default();
    let (workspace, project, task, report) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let latest = Latest {
        workspace_id: workspace,
        project_id: project,
        attempt_id: Uuid::new_v4(),
        result_id: report,
        outcome: "success".into(),
        changed: true,
        head: oid('a'),
        base: oid('b'),
        conclusion: String::new(),
    };
    port.bound.lock().unwrap().insert(project);
    port.known.lock().unwrap().insert((task, report));
    port.latest.lock().unwrap().insert(task, latest.clone());
    let input = json!({"task":task,"result_id":report});
    let lookup = || named(&port, &input, (workspace, project), false);
    assert_eq!(lookup().await.unwrap(), Named::Latest { task, latest });
    port.latest
        .lock()
        .unwrap()
        .get_mut(&task)
        .unwrap()
        .result_id = Uuid::new_v4();
    assert_eq!(lookup().await.unwrap(), Named::Refused("stale_result"));
}
