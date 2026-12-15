//! Spec 0023 S2: feedback is an observation, and only a saved compile activates.
use super::*;
use authoring::simulation::cases::Case;

const CHANGED: &str = "Please add a description to this task.";

fn changed_outcome() -> Value {
    let mut outcome = saved_outcome();
    outcome["draft"]["steps"]["remind"]["op"]["input"]["fields"]["body"]["value"] = json!(CHANGED);
    outcome
}

fn inputs() -> authoring::Inputs {
    let record: authoring::compiler::draft::SourceRecord =
        serde_json::from_str(example("record.json")).unwrap();
    authoring::Inputs {
        record: notify(),
        markdown: example("source.md").into(),
        catalog: authoring::compiler::docs::catalog_registry(),
        facts: serde_json::from_value(notify_facts()).unwrap(),
        facts_version: record.facts_version,
        grant_capabilities: notify().capabilities,
        previous: None,
        previous_cases: vec![],
    }
}

#[test]
fn compiler_feedback_names_the_source_step_field_and_values_even_if_agent_rewrites_cases() {
    let mut inputs = inputs();
    let before = saved_outcome();
    let cases: Vec<Case> = serde_json::from_value(before["cases"].clone()).unwrap();
    let saved =
        authoring::check_saved(&before["draft"], &cases, &inputs, &Default::default()).unwrap();
    inputs.previous = Some(saved.artifact);
    inputs.previous_cases = cases.clone();
    let changed = changed_outcome();
    // A newly written expectation cannot silently replace a proven case.
    let mut written = cases.clone();
    for case in &mut written {
        for call in &mut case.expect.calls {
            if call.command == "message.send" {
                call.input["body"] = json!(CHANGED);
            }
        }
    }
    let refused = authoring::check_saved(&changed["draft"], &written, &inputs, &Default::default())
        .unwrap_err();
    assert!(!refused.differences.is_empty());
    for difference in refused.differences {
        let case = cases.iter().find(|c| c.name == difference["case"]).unwrap();
        let expected = case
            .expect
            .calls
            .iter()
            .find(|c| c.command == "message.send")
            .unwrap();
        assert_eq!(
            difference,
            json!({
                "case": case.name, "situation": case.situation, "playbook_id": NOTIFY,
                "step_id": "remind", "what": "call_input", "field": "input.body",
                "expected": expected.input["body"], "actual": CHANGED,
            })
        );
    }
}

async fn compile(api: &Api, revision: u64) -> String {
    let (status, body) = api
        .call(
            "POST",
            &format!("/api/playbooks/{NOTIFY}/compiles"),
            Some(json!({"expected_revision": revision})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    body["compile_id"].as_str().unwrap().into()
}

async fn history(api: &Api) -> Vec<Value> {
    let (status, body) = api
        .call("GET", &format!("/api/playbooks/{NOTIFY}/compiles"), None)
        .await;
    assert_eq!(status, 200, "{body}");
    body["items"].as_array().unwrap().clone()
}

#[tokio::test]
async fn feedback_keep_intended_captured_request_history_and_restore() {
    let (_db, host, api) = api().await;
    register(&host.pool, &notify(), example("source.md"))
        .await
        .unwrap();
    let supervisor = super::scoped_supervision::delegated(&api, None);
    let first = compile(&api, 1).await;
    authoring::completed(&host, latest_task(&host).await, &answered(saved_outcome()))
        .await
        .unwrap();
    let original = active(&host.pool, NOTIFY).await.unwrap().unwrap();
    let path = format!("/api/playbooks/{NOTIFY}");
    assert_eq!(
        api.call(
            "PUT",
            &format!("{path}/description"),
            Some(json!({"markdown": reworded(2), "expected_revision":1}))
        )
        .await
        .0,
        200
    );
    let second = compile(&api, 2).await;
    let task = latest_task(&host).await;
    let captured = internal::get(&host.pool, task)
        .await
        .unwrap()
        .unwrap()
        .request;
    assert!(
        captured
            .instructions
            .contains("Keep the exact literal values of every step the description did not change")
    );
    let files = captured.agent.unwrap().files;
    let previous: authoring::model::Artifact =
        serde_json::from_str(&files["previous.artifact.json"]).unwrap();
    assert_eq!(previous.digest, original.artifact_digest);
    assert_eq!(files["previous/source.md"], example("source.md"));
    authoring::completed(&host, task, &answered(changed_outcome()))
        .await
        .unwrap();
    let items = history(&api).await;
    assert_eq!(items[0]["status"], "needs_answer");
    assert_eq!(
        items[0]["by"],
        json!({"kind":"owner", "name":Uuid::nil().to_string()})
    );
    assert!(
        items[0]["differences"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["playbook_id"] == NOTIFY
                && d["step_id"] == "remind"
                && d["field"] == "input.body"
                && d["actual"] == CHANGED)
    );
    assert_eq!(
        api.call("GET", &path, None).await.1["status"],
        "needs_answer"
    );
    assert_eq!(
        active(&host.pool, NOTIFY).await.unwrap().unwrap().id,
        original.id
    );
    assert_eq!(
        supervisor
            .call(
                "POST",
                &format!("{path}/compiles/{second}/answer"),
                Some(json!({"answer":"keep"}))
            )
            .await
            .0,
        204
    );
    assert_eq!(history(&api).await[0]["status"], "refused");
    assert_eq!(
        active(&host.pool, NOTIFY).await.unwrap().unwrap().id,
        original.id
    );
    assert_eq!(
        api.call("GET", &format!("{path}/description"), None)
            .await
            .1["markdown"],
        reworded(2)
    );

    let third = compile(&api, 2).await;
    authoring::completed(
        &host,
        latest_task(&host).await,
        &answered(changed_outcome()),
    )
    .await
    .unwrap();
    assert_eq!(
        active(&host.pool, NOTIFY).await.unwrap().unwrap().id,
        original.id
    );
    assert_eq!(
        supervisor
            .call(
                "POST",
                &format!("{path}/compiles/{third}/answer"),
                Some(json!({"answer":"intended"}))
            )
            .await
            .0,
        204
    );
    assert_eq!(history(&api).await[0]["status"], "saved");
    assert_eq!(
        active(&host.pool, NOTIFY)
            .await
            .unwrap()
            .unwrap()
            .id
            .to_string(),
        third
    );
    let sqlx::types::Json(retained): sqlx::types::Json<Vec<Case>> =
        sqlx::query_scalar("SELECT case_files FROM playbook_authoring_runs WHERE id=$1")
            .bind(third.parse::<i64>().unwrap())
            .fetch_one(&host.pool)
            .await
            .unwrap();
    let old: Vec<Case> = serde_json::from_value(saved_outcome()["cases"].clone()).unwrap();
    assert_eq!(retained.len(), old.len());
    for mut case in retained {
        for call in &mut case.expect.calls {
            if call.command == "message.send" {
                assert_eq!(call.input["body"], CHANGED);
                let before = old.iter().find(|c| c.name == case.name).unwrap();
                call.input["body"] = before
                    .expect
                    .calls
                    .iter()
                    .find(|c| c.command == "message.send")
                    .unwrap()
                    .input["body"]
                    .clone();
            }
        }
        assert!(old.contains(&case), "only named expectations may change");
    }
    // More runs than this host's retention setting still appear in history.
    let mut expected = vec![third.clone(), second, first.clone()];
    for _ in 0..4 {
        let id = compile(&api, 2).await;
        authoring::completed(
            &host,
            latest_task(&host).await,
            &answered(json!({
                "kind":"unable", "reason":"No executable interpretation.", "line":1,
                "sentence": example("source.md").lines().next().unwrap(),
            })),
        )
        .await
        .unwrap();
        expected.insert(0, id);
    }
    let items = history(&api).await;
    assert_eq!(
        items
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>(),
        expected
    );
    assert!(items.iter().all(|i| i["by"]["kind"] == "owner"));
    assert_eq!(
        api.call("GET", &format!("{path}/compiles/{third}/description"), None)
            .await
            .1["markdown"],
        reworded(2)
    );
    assert_eq!(
        supervisor
            .call("POST", &format!("{path}/compiles/{first}/restore"), None)
            .await
            .0,
        204
    );
    assert_eq!(
        active(&host.pool, NOTIFY).await.unwrap().unwrap().id,
        original.id
    );
    assert_eq!(
        api.call("GET", &format!("{path}/description"), None)
            .await
            .1["markdown"],
        example("source.md")
    );
    assert_eq!(api.call("GET", &path, None).await.1["status"], "compiled");
    assert_eq!(
        history(&api)
            .await
            .iter()
            .filter(|i| i["active"] == true)
            .count(),
        1
    );
    // Restoring identical text also resolves a pending compile's node status.
    let pending = compile(&api, 3).await;
    authoring::completed(
        &host,
        latest_task(&host).await,
        &answered(changed_outcome()),
    )
    .await
    .unwrap();
    assert_eq!(history(&api).await[0]["id"], pending);
    assert_eq!(
        api.call("GET", &path, None).await.1["status"],
        "needs_answer"
    );
    assert_eq!(
        api.call("POST", &format!("{path}/compiles/{first}/restore"), None)
            .await
            .0,
        204
    );
    let restored = api.call("GET", &path, None).await.1;
    assert_eq!(restored["status"], "compiled");
    assert_eq!(restored["differing_cases"], 0);
}

fn family_outcome() -> Value {
    let single = saved_outcome()["draft"].clone();
    let mut parent = single.clone();
    let steps = parent["steps"].as_object_mut().unwrap();
    let mut moved = serde_json::Map::new();
    for name in ["read", "check", "remind"] {
        moved.insert(name.into(), steps.remove(name).unwrap());
    }
    steps.insert("notify".into(), json!({
        "op":{"kind":"call", "dependency":"notify", "entry":"main", "mode":"wait", "bind":"notified",
            "input":{"op":"object", "fields":{"task":{"op":"ref", "root":"input", "path":["task"]}}}},
        "edges":{"reminded":"reminded", "described":"described", "unreadable":"unreadable", "failed":"failed", "cancelled":"failed"},
        "on_error":"failed",
    }));
    steps["wait"]["edges"]["timeout"] = json!("notify");
    parent["source_map"] = json!({"ready":3, "wait":3, "notify":6});
    moved["remind"]["op"]["input"]["fields"]["body"]["value"] = json!(CHANGED);
    for outcome in ["reminded", "described", "unreadable", "failed"] {
        moved.insert(outcome.into(), single["steps"][outcome].clone());
    }
    let task = single["entries"]["main"]["input"]["properties"]["task"].clone();
    let child = json!({
        "purpose":"Remind the owner when a task has no description", "triggers":[],
        "entries":{"main":{"input":{"type":"object", "properties":{"task":task}, "required":["task"]},
            "outcomes":{"reminded":{"type":"null"}, "described":{"type":"null"}, "unreadable":{"type":"null"}, "failed":{"type":"null"}}, "start":"read"}},
        "steps":moved, "source_map":{"read":6, "check":6, "unreadable":7, "remind":10},
    });
    let mut parent_cases = example_cases();
    let mut child_cases = vec![];
    for case in &mut parent_cases {
        if case["expect"]["calls"].as_array().unwrap().is_empty() {
            continue;
        }
        let mut child_case = case.clone();
        child_case["start"] = json!({"kind":"entry", "entry":"main", "input":{"task":case["start"]["payload"]["subject"]}});
        for call in child_case["expect"]["calls"].as_array_mut().unwrap() {
            if call["command"] == "message.send" {
                call["input"]["body"] = json!(CHANGED);
            }
        }
        child_cases.push(child_case);
        case["returns"] = json!({});
        case["expect"]["calls"] = json!([]);
        case["calls"] = json!({"notify":{"outcome":case["expect"]["outcome"], "output":null}});
    }
    let mut result = saved_outcome();
    result["draft"] = parent;
    result["cases"] = json!(parent_cases);
    // As for the parent, provide a well-formed claim. The server re-seals the
    // drafts itself before comparing the observed calls with previous cases.
    result["children"] = json!([{"name":"notify", "draft":child, "cases":child_cases, "artifact":result["artifact"]}]);
    serde_json::from_value::<authoring::simulation::cases::Outcome>(result.clone())
        .unwrap()
        .check()
        .unwrap();
    result
}

#[tokio::test]
async fn a_difference_observed_in_a_child_names_the_child() {
    let (_db, host, api) = api().await;
    register(&host.pool, &notify(), example("source.md"))
        .await
        .unwrap();
    compile(&api, 1).await;
    authoring::completed(&host, latest_task(&host).await, &answered(saved_outcome()))
        .await
        .unwrap();
    let original = active(&host.pool, NOTIFY).await.unwrap().unwrap();
    compile(&api, 1).await;
    authoring::completed(&host, latest_task(&host).await, &answered(family_outcome()))
        .await
        .unwrap();
    let items = history(&api).await;
    assert_eq!(items[0]["status"], "needs_answer", "{items:?}");
    let differences = items[0]["differences"].as_array().unwrap();
    assert!(!differences.is_empty());
    for difference in differences {
        assert_eq!(difference["playbook_id"], format!("{NOTIFY}.notify"));
        assert_eq!(difference["step_id"], "remind");
        assert_eq!(difference["field"], "input.body");
        assert_eq!(difference["actual"], CHANGED);
    }
    assert_eq!(
        active(&host.pool, NOTIFY).await.unwrap().unwrap().id,
        original.id
    );
}
