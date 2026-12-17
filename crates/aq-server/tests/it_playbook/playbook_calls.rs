use super::playbook_authoring::{Api, Host, SOURCES, answered, api, example, saved_outcome};
use aq_playbook_authoring as authoring;
use aq_playbook_host::runner::{Engine, MemoryStorage};
use aq_server::test_support::TestDb;
use serde_json::{Value, json};

fn registration(id: &str, commands: &[&str]) -> Value {
    json!({
        "id": id, "binding": format!("aq.{id}"), "purpose": "Test a playbook call",
        "markdown": "Read and return an outcome.", "commands": commands, "events": []
    })
}

async fn setup() -> (TestDb, Host, Api) {
    let (db, mut host, _) = api().await;
    host.runner = Some(
        Engine::new(MemoryStorage::retaining_settled(), "calls", "owner")
            .unwrap()
            .into(),
    );
    let api = Api::new(&host);
    (db, host, api)
}

async fn register(api: &Api, body: Value) -> Value {
    let (status, response) = command(api, "playbook.source.register", body).await;
    assert_eq!(status, 200, "{response}");
    response
}

async fn command(api: &Api, name: &str, params: Value) -> (u16, Value) {
    let spec = aq_server::commands::registry().get(name).unwrap();
    let route = spec.owner.as_ref().unwrap();
    let request = aq_command_registry::CommandRequest {
        params: params.as_object().unwrap().clone(),
        ..Default::default()
    };
    let forwarded = spec.forward(route, &request, None).unwrap();
    api.call(forwarded.method, &forwarded.uri, forwarded.body)
        .await
}

async fn complete(host: &Host, run: &Value, outcome: Value) {
    let task = serde_json::from_value(run["latest"]["internal_task_id"].clone()).unwrap();
    authoring::completed(host, task, &answered(outcome))
        .await
        .unwrap();
}

async fn read(api: &Api, id: &str) -> Value {
    let (status, response) = api.call("GET", &format!("{SOURCES}/{id}"), None).await;
    assert_eq!(status, 200, "{response}");
    response
}

fn returned(outcome: &str) -> Value {
    json!({"op": {"kind": "return", "outcome": outcome, "output": {"op": "literal", "value": null}},
           "edges": {}, "on_error": null})
}

fn case(index: usize, expected: &str) -> Value {
    json!({
        "name": format!("case {index}"), "situation": format!("Run the playbook in case {index}"),
        "start": {"kind": "entry", "entry": "main", "input": null},
        "expect": {"outcome": expected, "calls": []}
    })
}

fn callee_save(outcome: &str, breaking: bool) -> Value {
    let mut outcomes = json!({"yes": {"type": "null"}, "no": {"type": "null"}});
    if breaking {
        outcomes[outcome] = json!({"type": "null"});
    }
    json!({
        "kind": "saved", "artifact": authoring::source_digest("artifact claim"),
        "facts_digest": authoring::source_digest("facts claim"),
        "draft": {
            "entries": {"main": {"input": {"type": "null"}, "outcomes": outcomes, "start": "done"}},
            "steps": {"done": returned(outcome)}, "triggers": [], "source_map": {}
        },
        "cases": (0..5).map(|index| case(index, outcome)).collect::<Vec<_>>()
    })
}

fn caller_save() -> Value {
    let cases: Vec<_> = [
        ("yes", "accepted"),
        ("no", "declined"),
        ("failed", "blocked"),
        ("cancelled", "abandoned"),
        ("yes", "accepted"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (outcome, expected))| {
        let mut c = case(index, expected);
        c["calls"] = json!({"aq.callee": {"outcome": outcome, "output": null}});
        c
    })
    .collect();
    json!({
        "kind": "saved", "artifact": authoring::source_digest("artifact claim"),
        "facts_digest": authoring::source_digest("facts claim"),
        "draft": {
            "entries": {"main": {"input": {"type": "null"}, "start": "call", "outcomes": {
                "accepted": {"type": "null"}, "declined": {"type": "null"},
                "blocked": {"type": "null"}, "abandoned": {"type": "null"},
                "broken": {"type": "null"}
            }}},
            "steps": {
                "call": {
                    "op": {"kind": "call", "dependency": "aq.callee", "entry": "main", "mode": "wait",
                           "bind": "child", "input": {"op": "literal", "value": null}},
                    "edges": {"yes": "accepted", "no": "declined", "failed": "blocked", "cancelled": "abandoned"},
                    "on_error": "broken"
                },
                "accepted": returned("accepted"), "declined": returned("declined"),
                "blocked": returned("blocked"), "abandoned": returned("abandoned"),
                "broken": returned("broken")
            },
            "triggers": [], "source_map": {}
        },
        "cases": cases
    })
}

fn caller_registration() -> Value {
    let mut body = registration("caller", &["work.read"]);
    body["callees"] = json!(["aq.callee"]);
    body
}

async fn author_both(host: &Host, api: &Api) -> (Value, Value) {
    let callee = register(api, registration("callee", &["work.read"])).await;
    complete(host, &callee, callee_save("yes", false)).await;
    let callee = read(api, "callee").await;
    assert_eq!(callee["latest"]["status"], "saved", "{callee}");
    let caller = register(api, caller_registration()).await;
    let task = serde_json::from_value(caller["latest"]["internal_task_id"].clone()).unwrap();
    let files = aq_internal_work::store::get(&host.pool, task)
        .await
        .unwrap()
        .unwrap()
        .request
        .agent
        .unwrap()
        .files;
    let record: authoring::compiler::draft::SourceRecord =
        serde_json::from_str(&files["record.json"]).unwrap();
    let callable = &record.callables["aq.callee"];
    assert_eq!(callable.binding, "aq.callee");
    assert_eq!(callee["active"]["artifact"], callable.artifact);
    assert!(files["CATALOG.md"].contains("aq.callee"));
    complete(host, &caller, caller_save()).await;
    let caller = read(api, "caller").await;
    assert_eq!(caller["latest"]["status"], "saved", "{caller}");
    (callee, caller)
}

async fn rewrite(api: &Api, current: &Value, markdown: &str) -> Value {
    let (status, response) = api
        .call(
            "PUT",
            &format!("{SOURCES}/callee/markdown"),
            Some(json!({"markdown": markdown, "expected_revision": current["revision"]})),
        )
        .await;
    assert_eq!(status, 200, "{response}");
    response
}

fn run_caller(host: &Host, expected: &str, callee_digest: &Value) {
    let runner = host.runner.as_ref().unwrap();
    let activation = &runner.snapshot().unwrap().bindings["aq.caller"];
    let root = runner
        .admit(
            "aq.caller",
            "main",
            Value::Null,
            activation.authority.clone(),
            100,
        )
        .unwrap();
    for _ in 0..10 {
        for run in runner.snapshot().unwrap().runs.values() {
            if !run.status.terminal() {
                runner.advance(&run.id, 100).unwrap();
            }
        }
    }
    let run = runner.store.settled_run(&runner.namespace, &root).unwrap();
    assert_eq!(run.outcome.as_deref(), Some(expected));
    let child = runner
        .store
        .settled_run(&runner.namespace, &run.children[0])
        .unwrap();
    assert_eq!(child.artifact, callee_digest.as_str().unwrap());
    assert_eq!(child.authority, run.authority);
}

#[tokio::test]
async fn a_caller_runs_its_callee_and_follows_its_outcome() {
    let (_db, host, api) = setup().await;
    let (callee, _) = author_both(&host, &api).await;
    run_caller(&host, "accepted", &callee["active"]["artifact"]);
}

#[tokio::test]
async fn a_caller_missing_a_callee_command_is_refused() {
    let (_db, host, api) = setup().await;
    let mut body = registration("notify-when-ready", &["work.read", "message.send"]);
    body["binding"] = json!("aq.callee");
    body["markdown"] = json!(example("source.md"));
    body["events"] = json!(["aq.work.changed"]);
    let callee = register(&api, body).await;
    complete(&host, &callee, saved_outcome()).await;
    let callee = read(&api, "notify-when-ready").await;
    assert_eq!(callee["latest"]["status"], "saved", "{callee}");
    let caller = register(&api, caller_registration()).await;
    complete(&host, &caller, caller_save()).await;
    let latest = &read(&api, "caller").await["latest"];
    assert_eq!(latest["refusal_code"], "callee_capabilities", "{latest}");
    assert!(latest["refusal"].as_str().unwrap().contains("message.send"));
}

#[tokio::test]
async fn a_callee_can_be_re_authored_without_touching_its_caller() {
    let (_db, host, api) = setup().await;
    let (callee, caller) = author_both(&host, &api).await;
    run_caller(&host, "accepted", &callee["active"]["artifact"]);
    let second = rewrite(&api, &callee, "Return no from now on.").await;
    complete(&host, &second, callee_save("no", false)).await;
    let second = read(&api, "callee").await;
    assert_eq!(second["latest"]["status"], "saved", "{second}");
    assert_ne!(second["active"]["artifact"], callee["active"]["artifact"]);
    assert_eq!(read(&api, "caller").await["active"], caller["active"]);
    run_caller(&host, "declined", &second["active"]["artifact"]);
}

#[tokio::test]
async fn a_breaking_callee_change_is_refused_while_a_caller_uses_it() {
    let (_db, host, api) = setup().await;
    let (callee, _) = author_both(&host, &api).await;
    let second = rewrite(
        &api,
        &callee,
        "Return an outcome the caller does not handle.",
    )
    .await;
    complete(&host, &second, callee_save("new", true)).await;
    let second = read(&api, "callee").await;
    let latest = &second["latest"];
    assert_eq!(
        latest["refusal_code"], "callee_interface_in_use",
        "{latest}"
    );
    assert!(latest["refusal"].as_str().unwrap().contains("caller"));
    assert_eq!(second["active"], callee["active"]);
    run_caller(&host, "accepted", &callee["active"]["artifact"]);
}

#[tokio::test]
async fn an_unknown_callee_is_refused_at_registration() {
    let (_db, host, api) = setup().await;
    let (status, response) = api.call("POST", SOURCES, Some(caller_registration())).await;
    assert_eq!(status, 400, "{response}");
    assert!(response["message"].as_str().unwrap().contains("aq.callee"));
    assert!(
        authoring::get(&host.pool, "caller")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_named_callee_without_an_active_binding_is_refused_at_save() {
    let (_db, host, api) = setup().await;
    register(&api, registration("callee", &["work.read"])).await;
    let caller = register(&api, caller_registration()).await;
    complete(&host, &caller, caller_save()).await;
    let latest = &read(&api, "caller").await["latest"];
    assert_eq!(latest["refusal_code"], "callee_not_active", "{latest}");
    assert!(latest["refusal"].as_str().unwrap().contains("aq.callee"));
}

#[tokio::test]
async fn editing_callees_validates_bindings_and_starts_a_new_run() {
    let (_db, host, api) = setup().await;
    let (callee, caller) = author_both(&host, &api).await;
    let operation = uuid::Uuid::new_v4();
    let edit = json!({
        "source_id": "caller", "markdown": "Read and return an outcome.",
        "expected_revision": caller["revision"], "operation_id": operation,
        "callees": []
    });
    let (status, removed) = command(&api, "playbook.source.edit", edit.clone()).await;
    assert_eq!(status, 200, "{removed}");
    assert!(
        authoring::get(&host.pool, "caller")
            .await
            .unwrap()
            .unwrap()
            .callees
            .is_empty()
    );
    assert_eq!(
        removed["revision"],
        caller["revision"].as_u64().unwrap() + 1
    );
    assert_ne!(removed["latest"]["run"], caller["latest"]["run"]);
    assert_eq!(removed["latest"]["status"], "running");
    let (status, repeated) = command(&api, "playbook.source.edit", edit.clone()).await;
    assert_eq!(status, 200, "{repeated}");
    assert_eq!(repeated["revision"], removed["revision"]);
    assert_eq!(repeated["latest"]["run"], removed["latest"]["run"]);
    let mut changed_retry = edit.clone();
    changed_retry["callees"] = json!(["aq.callee"]);
    assert_eq!(
        command(&api, "playbook.source.edit", changed_retry).await.0,
        409
    );
    let mut edit = edit;
    edit.as_object_mut().unwrap().remove("operation_id");
    edit["callees"] = json!(["aq.callee"]);
    assert_eq!(
        command(&api, "playbook.source.edit", edit.clone()).await.0,
        409
    );
    edit["expected_revision"] = removed["revision"].clone();
    for invalid in ["aq.missing", "aq.caller"] {
        edit["callees"] = json!([invalid]);
        let (status, refused) = command(&api, "playbook.source.edit", edit.clone()).await;
        assert_eq!(status, 400, "{refused}");
        let unchanged = read(&api, "caller").await;
        assert_eq!(unchanged["revision"], removed["revision"]);
        assert!(
            authoring::get(&host.pool, "caller")
                .await
                .unwrap()
                .unwrap()
                .callees
                .is_empty()
        );
    }
    edit["callees"] = json!(["aq.callee"]);
    edit["markdown"] = json!("Call the child and return its outcome.");
    let (status, restored) = command(&api, "playbook.source.edit", edit).await;
    assert_eq!(status, 200, "{restored}");
    assert_eq!(
        authoring::get(&host.pool, "caller")
            .await
            .unwrap()
            .unwrap()
            .callees,
        vec!["aq.callee"]
    );
    assert_ne!(restored["latest"]["run"], removed["latest"]["run"]);
    complete(&host, &restored, caller_save()).await;
    let saved = read(&api, "caller").await;
    assert_eq!(saved["latest"]["status"], "saved", "{saved}");
    run_caller(&host, "accepted", &callee["active"]["artifact"]);
    let (status, unchanged_callees) = command(
        &api,
        "playbook.source.edit",
        json!({
            "source_id": "caller", "markdown": "Still call the child.",
            "expected_revision": saved["revision"]
        }),
    )
    .await;
    assert_eq!(status, 200, "{unchanged_callees}");
    assert_eq!(
        authoring::get(&host.pool, "caller")
            .await
            .unwrap()
            .unwrap()
            .callees,
        vec!["aq.callee"]
    );
}
