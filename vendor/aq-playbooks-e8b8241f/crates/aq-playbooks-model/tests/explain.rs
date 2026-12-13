#![cfg(feature = "scoped_playbooks")]
use aq_playbooks_model::{explain::*, *};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

fn artifact() -> Artifact {
    serde_json::from_str(include_str!("fixtures/coding.artifact.json")).unwrap()
}
fn r(name: &str) -> Value {
    json!({"op":"ref","root":name,"path":[]})
}
fn artifacts() -> Vec<Artifact> {
    let ops = vec![
        json!({"kind":"invoke","command":{"name":"work.read","fingerprint":"contract"},"input":{"op":"object","fields":{"task":r("input")}},"bind":"handle","retry":{"max_attempts":3,"backoff_ms":45,"outcomes":["busy"]}}),
        json!({"kind":"decide","predicate":{"op":"eq","left":r("input"),"right":{"op":"literal","value":{"all":[1,true,null,"long literal stays visible"]}}}}),
        json!({"kind":"wait","event":null,"correlation":{"subject":r("input")},"minimum_revision":{"op":"literal","value":7},"deadline_ms":53,"bind":"event_value"}),
        json!({"kind":"call","dependency":"child","entry":"main","input":{"op":"object","fields":{"task":r("input")}},"mode":"owned_async","bind":"child_value"}),
        json!({"kind":"join","members":[r("handle")],"member_keys":["first"],"mode":"any_accepted","accepted_outcomes":["ok"],"deadline_ms":67,"remaining":"cancel","bind":"joined"}),
        json!({"kind":"for_each","collection":{"op":"literal","value":[1,2]},"item":"element","body":"body","next":"end","max_items":3,"concurrency":2,"on_failure":"continue"}),
        json!({"kind":"return","outcome":"ok","output":r("input")}),
    ];
    ops.into_iter().map(|op| {
        let mut a = artifact();
        a.content.playbook.steps.clear();
        a.content.playbook.steps.insert("subject".into(),serde_json::from_value(json!({"op":op,"edges":{"true":"body","false":"end","unknown":"end"},"on_error":"end"})).unwrap());
        for id in ["body","end"] {
            a.content.playbook.steps.insert(id.into(), Step {op:Operation::Return { outcome:"ok".into(),output:Expr::literal(Value::Null) },edges:BTreeMap::new(),on_error:None});
        }
        a.content.dependencies.insert("child".into(),CallableDependency {
            binding:"child".into(),selection:DependencySelection::Exact,artifact:"child-artifact".into(),
            interfaces:BTreeMap::from([("main".into(),EntryPoint {input:Schema::object(BTreeMap::from([("task".into(),Schema::string(50))])),outcomes:BTreeMap::from([("ok".into(),Schema::Boolean),("unhandled".into(),Schema::Null)]),start:"end".into()})]),capabilities:Default::default(),scope:"project".into(),dependencies:Default::default()
        });
        a.content.source_map.insert("steps.subject".into(),SourceLocation {line:12,column:4});
        Artifact::seal(a.content).unwrap()
    }).collect()
}
// Rebuild independently; no raw fields and no catch-all copy from detail.
fn rebuild(s: &StepDetail) -> Value {
    let d = &s.detail;
    let expr = |name: &str| d[name]["expr"].clone();
    let mut op = match s.kind.as_str() {
        "invoke" => {
            json!({"command":d["command"],"input":expr("input_expr"),"bind":d["bind"],"retry":d["retry"]})
        }
        "decide" => json!({"predicate":expr("condition")}),
        "wait" => {
            let correlation: BTreeMap<_, _> = d["correlation"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| (f["name"].as_str().unwrap(), f["formula"]["expr"].clone()))
                .collect();
            json!({"event":d["event"],"correlation":correlation,"minimum_revision":if d["minimum_revision"].is_null() {Value::Null} else {expr("minimum_revision")},"deadline_ms":d["deadline_ms"],"bind":d["bind"]})
        }
        "call" => {
            json!({"dependency":d["dependency"],"entry":d["entry"],"input":expr("input_expr"),"mode":d["mode"],"bind":d["bind"]})
        }
        "join" => {
            json!({"members":d["members"].as_array().unwrap().iter().map(|m| m["formula"]["expr"].clone()).collect::<Vec<_>>(),"member_keys":d["member_keys"],"mode":d["mode"],"accepted_outcomes":d["accepted_outcomes"],"deadline_ms":d["deadline_ms"],"remaining":d["remaining"],"bind":d["bind"]})
        }
        "for_each" => {
            json!({"collection":expr("items"),"item":d["item"],"body":d["body"][0],"next":d["next"],"max_items":d["max_items"],"concurrency":d["concurrency"],"on_failure":d["on_failure"]})
        }
        "return" => json!({"outcome":d["outcome"],"output":expr("output")}),
        kind => panic!("unrendered kind {kind}"),
    };
    op["kind"] = json!(s.kind);
    let edges: BTreeMap<_, _> = s
        .exits
        .iter()
        .filter_map(|e| e.to.as_ref().map(|to| (&e.label, to)))
        .collect();
    json!({"op":op,"edges":edges,"on_error":s.error_exit.as_ref().map(|e| &e.to)})
}
fn walk_fields(raw: &Value, rebuilt: &Value, path: &str) {
    match raw {
        Value::Object(fields) => {
            for (key, value) in fields {
                assert!(
                    rebuilt.get(key).is_some(),
                    "unrendered compiled field {path}.{key}"
                );
                walk_fields(value, &rebuilt[key], &format!("{path}.{key}"));
            }
        }
        Value::Array(items) => {
            assert_eq!(items.len(), rebuilt.as_array().unwrap().len(), "{path}");
            for (i, value) in items.iter().enumerate() {
                walk_fields(value, &rebuilt[i], &format!("{path}[{i}]"));
            }
        }
        _ => assert_eq!(raw, rebuilt, "{path}"),
    }
}
fn snapshot(name: &str, graph: &GraphDetail) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/explain_snapshots")
        .join(format!("{name}.json"));
    let actual = format!("{}\n", serde_json::to_string_pretty(graph).unwrap());
    if std::env::var_os("UPDATE_EXPLAIN_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &actual).unwrap();
    }
    assert_eq!(actual, std::fs::read_to_string(path).unwrap());
}
#[test]
fn every_kind_snapshot_completeness_and_round_trip() {
    for a in artifacts() {
        let graph = describe(&a, &BTreeMap::new());
        let subject = graph.steps.iter().find(|s| s.id == "subject").unwrap();
        snapshot(&subject.kind, &graph);
        for s in &graph.steps {
            let rebuilt = rebuild(s);
            let raw = serde_json::to_value(&s.raw).unwrap();
            walk_fields(&raw, &rebuilt, &s.id);
            assert_eq!(raw, rebuilt);
            let rebuilt: Step = serde_json::from_value(rebuilt).unwrap();
            assert_eq!(s.raw, rebuilt);
            assert_eq!(s.raw, a.content.playbook.steps[&s.id]);
        }
        assert_eq!(graph, describe(&a, &BTreeMap::new()));
        assert_eq!(
            subject.source,
            Some(Source {
                line: 12,
                column: 4,
                text: None
            })
        );
    }
}
#[test]
fn absent_caller_exit_and_input_writer_are_null() {
    let a = artifacts()
        .into_iter()
        .find(|a| {
            matches!(
                a.content.playbook.steps["subject"].op,
                Operation::Call { .. }
            )
        })
        .unwrap();
    let g = describe(&a, &BTreeMap::new());
    let d = &g.steps.iter().find(|s| s.id == "subject").unwrap().detail;
    assert!(
        d["outcomes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|o| o["exit"].is_null())
    );
    assert_eq!(d["input"][0]["required"], json!(Schema::string(50)));
    assert_eq!(
        d["input"][0]["formula"]["refs"],
        json!([{"name":"input","written_by":null}])
    );
}
#[test]
fn completeness_walker_rejects_new_unrendered_field() {
    assert!(
        std::panic::catch_unwind(|| walk_fields(&json!({"new_field":1}), &json!({}), "op"))
            .is_err()
    );
}

#[test]
fn joins_resolve_producers_and_group_no_match_chains() {
    let mut a = artifacts().remove(4);
    let invoke: Step = serde_json::from_value(json!({"op":{"kind":"invoke","command":{"name":"work.read","fingerprint":"contract"},"input":{"op":"literal","value":{}},"bind":"handle","retry":null},"edges":{},"on_error":null})).unwrap();
    a.content.playbook.steps.insert("producer".into(), invoke);
    let mut join = a.content.playbook.steps["subject"].clone();
    join.edges = BTreeMap::from([("no_match".into(), "second".into())]);
    a.content
        .playbook
        .steps
        .insert("subject".into(), join.clone());
    join.edges.clear();
    a.content.playbook.steps.insert("second".into(), join);
    let g = describe(&a, &BTreeMap::new());
    let subject = g.steps.iter().find(|s| s.id == "subject").unwrap();
    assert_eq!(subject.detail["members"][0]["written_by"], "producer");
    assert_eq!(subject.detail["members"][0]["command"], "work.read");
    assert_eq!(
        g.chains,
        vec![Chain {
            label: "handle".into(),
            member: "handle".into(),
            steps: vec!["subject".into(), "second".into()]
        }]
    );
    let value = g.values.iter().find(|v| v.name == "handle").unwrap();
    assert_eq!(value.written_by, ["producer"]);
    assert!(value.read_by.contains(&Reader {
        step_id: "subject".into(),
        path: "members[0]".into()
    }));
    // A cycle must still produce a finite description.
    a.content
        .playbook
        .steps
        .get_mut("second")
        .unwrap()
        .edges
        .insert("no_match".into(), "subject".into());
    assert_eq!(describe(&a, &BTreeMap::new()).chains[0].steps.len(), 2);
}

#[test]
fn formulas_render_all_operators_literals_and_lexical_names() {
    let lit = |v: Value| json!({"op":"literal","value":v});
    let one = lit(json!(1));
    let yes = lit(json!(true));
    let array = lit(json!([1, 2]));
    let examples = vec![
        lit(json!({"long":"x".repeat(180),"op":"ref","root":"not_a_reader"})),
        r("input"),
        json!({"op":"object","fields":{"flag":yes}}),
        json!({"op":"array","items":[one]}),
        json!({"op":"exists","value":r("input")}),
        json!({"op":"not","value":yes}),
        json!({"op":"and","values":[yes,yes]}),
        json!({"op":"or","values":[yes,yes]}),
        json!({"op":"eq","left":one,"right":one}),
        json!({"op":"lt","left":one,"right":lit(json!(2))}),
        json!({"op":"contains","collection":array,"value":one}),
        json!({"op":"map","collection":array,"item":"local","value":r("local"),"max_items":4}),
        json!({"op":"filter","collection":array,"item":"local","predicate":{"op":"eq","left":r("local"),"right":one},"max_items":4}),
        json!({"op":"difference","left":array,"right":array,"identity":["id"],"max_items":4}),
        json!({"op":"lookup","key":r("input"),"cases":[{"when":"project-id","then":one},{"when":{"op":"ref","root":true},"then":one}],"default":lit(json!("default"))}),
        json!({"op":"let","bindings":[{"name":"local","value":r("input")}],"body":r("local")}),
    ];
    let mut a = artifact();
    a.content.definitions.insert(
        "projects".into(),
        CapturedDefinition {
            version: "1".into(),
            digest: "display".into(),
            value: json!([{"id":"project-id","name":"The Project"}]),
        },
    );
    for expr in examples {
        let expr: Expr = serde_json::from_value(expr).unwrap();
        a.content.playbook.steps.insert(
            "expression".into(),
            Step {
                op: Operation::Return {
                    outcome: "ok".into(),
                    output: expr.clone(),
                },
                edges: Default::default(),
                on_error: None,
            },
        );
        let g = describe(&a, &BTreeMap::new());
        let d = &g
            .steps
            .iter()
            .find(|s| s.id == "expression")
            .unwrap()
            .detail["output"];
        assert_eq!(d["expr"], json!(expr));
        assert!(!d["text"].as_str().unwrap().is_empty());
        assert!(
            d["refs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["name"] != "local" && r["name"] != "not_a_reader")
        );
        if let Expr::Literal { value } = &expr {
            assert_eq!(d["text"], value.to_string());
        }
        if matches!(expr, Expr::Lookup { .. }) {
            assert_eq!(
                d["names"],
                json!([{"id":"project-id","name":"The Project"}])
            );
        }
    }
}

#[test]
fn option_fields_and_whole_object_inputs_remain_lossless() {
    for mut a in artifacts() {
        match &mut a.content.playbook.steps.get_mut("subject").unwrap().op {
            Operation::Invoke { retry, input, .. } => {
                *retry = None;
                *input = Expr::reference("input");
            }
            Operation::Wait {
                event,
                correlation,
                minimum_revision,
                ..
            } => {
                *event = Some(ContractRef {
                    name: "event".into(),
                    fingerprint: "contract".into(),
                });
                correlation.clear();
                *minimum_revision = None;
            }
            Operation::Join { member_keys, .. } => member_keys.clear(),
            Operation::Call { input, .. } => *input = Expr::reference("input"),
            _ => {}
        }
        for s in describe(&a, &BTreeMap::new()).steps {
            assert_eq!(json!(s.raw), rebuild(&s));
        }
    }
}

#[test]
fn called_entries_and_joined_playbooks_resolve_from_dependencies() {
    let mut a = artifacts().remove(3);
    let mut child = artifact();
    child.content.playbook.id = "called-playbook".into();
    child.content.source.header.id = "Called Playbook".into();
    child.content.playbook.entries.insert(
        "main".into(),
        EntryPoint {
            input: Schema::object(BTreeMap::from([("task".into(), Schema::string(100))])),
            outcomes: BTreeMap::from([("ok".into(), Schema::Boolean)]),
            start: "end".into(),
        },
    );
    a.content
        .playbook
        .steps
        .get_mut("subject")
        .unwrap()
        .edges
        .insert("ok".into(), "end".into());
    let mut join = artifacts()
        .remove(4)
        .content
        .playbook
        .steps
        .remove("subject")
        .unwrap();
    if let Operation::Join { members, .. } = &mut join.op {
        *members = vec![Expr::Ref {
            root: "vars".into(),
            path: vec!["child_value".into()],
        }];
    }
    a.content.playbook.steps.insert("join_child".into(), join);
    let deps = BTreeMap::from([("child-artifact".into(), child)]);
    let g = describe(&a, &deps);
    let d = &g.steps.iter().find(|s| s.id == "subject").unwrap().detail;
    assert_eq!(d["playbook_id"], "called-playbook");
    assert_eq!(d["playbook_name"], "Called Playbook");
    assert_eq!(d["input"][0]["required"], json!(Schema::string(100)));
    assert_eq!(
        d["outcomes"],
        json!([{"name":"ok","returns":{"type":"boolean"},"exit":"end"}])
    );
    let m = &g
        .steps
        .iter()
        .find(|s| s.id == "join_child")
        .unwrap()
        .detail["members"][0];
    assert_eq!(m["written_by"], "subject");
    assert_eq!(m["playbook_id"], "called-playbook");
    assert!(m["command"].is_null());
}
