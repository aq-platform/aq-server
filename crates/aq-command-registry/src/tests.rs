use super::*;
use std::collections::BTreeMap;

#[test]
fn supervisor_mail_forwards_outer_operation_id_in_both_directions() {
    let registry = Registry::new(&actions()).unwrap();
    let send = registry.get("message.send").unwrap();
    let route = send.supervisor.as_ref().unwrap();
    assert_eq!(route.path, "/v1/supervisor/messages/send");
    // Global -> project and project -> global use the same recipient kind.
    for target in [Uuid::from_u128(1), Uuid::from_u128(2)] {
        let operation = Uuid::new_v4();
        let mut request = request(json!({
            "message_id": Uuid::new_v4(), "thread_id": target,
            "recipient": {"kind": "global_supervisor", "conversation_id": target},
            "body": "Check stuck work and reply by mail."
        }));
        request.operation_id = Some(operation);
        let mut expected = Value::Object(request.params.clone());
        expected["operation_id"] = json!(operation);
        let forwarded = send.forward(route, &request, None).unwrap();
        assert_eq!(forwarded.body, Some(expected));
        // A caller that already supplies the body ID retains that identity.
        let body_operation = Uuid::new_v4();
        request
            .params
            .insert("operation_id".into(), json!(body_operation));
        let body = send.forward(route, &request, None).unwrap().body.unwrap();
        assert_eq!(body["operation_id"], json!(body_operation));
        assert_eq!(body["thread_id"], json!(target));
    }
}

#[test]
fn supervisor_ack_forwards_outer_operation_id() {
    let registry = Registry::new(&actions()).unwrap();
    let ack = registry.get("message.ack").unwrap();
    let route = ack.supervisor.as_ref().unwrap();
    let operation = Uuid::new_v4();
    let mut request = request(json!({
        "recipient": {"kind":"global_supervisor", "conversation_id":Uuid::new_v4()},
        "message_id":Uuid::new_v4(), "disposition":"read"
    }));
    request.operation_id = Some(operation);
    let body = ack.forward(route, &request, None).unwrap().body.unwrap();
    assert_eq!(body["operation_id"], json!(operation));
    let explicit = Uuid::new_v4();
    request
        .params
        .insert("operation_id".into(), json!(explicit));
    let body = ack.forward(route, &request, None).unwrap().body.unwrap();
    assert_eq!(body["operation_id"], json!(explicit));
}

fn actions() -> Vec<ActionSpec> {
    vec![
        ActionSpec {
            kind: "task.create",
            grant: "task.create.subtask",
            target: TargetRule::ParentTask {
                field: "parent_id",
                unparented: "task.create.project",
            },
        },
        ActionSpec {
            kind: "task.graph.create",
            grant: "task.create.subtask",
            target: TargetRule::ParentTask {
                field: "parent_id",
                unparented: "task.create.project",
            },
        },
        ActionSpec {
            kind: "task.comment.add",
            grant: "comment.write",
            target: TargetRule::Subject,
        },
        ActionSpec {
            kind: "decision.resolve",
            grant: "decision.resolve",
            target: TargetRule::Subject,
        },
    ]
}

#[test]
fn registry_merges_actions_and_refuses_disagreement() {
    let r = Registry::new(&actions()).unwrap();
    let add = r.get("task.comment.add").unwrap();
    assert_eq!(add.owner, Some(Route::action()));
    assert_eq!(add.agent.unwrap().path, "/v1/agent/comments");
    let resolve = r.get("decision.resolve").unwrap();
    assert!(resolve.owner_only() && resolve.agent.is_none());
    assert!(!add.owner_only());
    assert_eq!(add.cli(), ["task", "comment", "add"]);
    let mut wrong = actions();
    wrong[2].grant = "comment.read";
    assert!(Registry::new(&wrong).is_err());
    // A catalog command that names the action union must be a registered action.
    assert!(Registry::new(&actions()[2..]).is_err());
}

fn request(params: Value) -> CommandRequest {
    CommandRequest {
        params: params.as_object().unwrap().clone(),
        ..Default::default()
    }
}

#[test]
fn forwarding_query_routes_validates_path_params() {
    let r = Registry::new(&actions()).unwrap();
    let show = r.get("task.show").unwrap();
    let p = Uuid::from_u128(2);
    // A declared query param follows the path params (queries.rs).
    let record = r.get("knowledge.show").unwrap();
    let f = record
        .forward(
            record.owner.as_ref().unwrap(),
            &request(json!({"project_id":p,"node_id":"t-1","revision":3})),
            None,
        )
        .unwrap();
    assert_eq!(
        f.uri,
        format!("/api/human/projects/{p}/knowledge/t-1?revision=3")
    );
    assert!(f.body.is_none());
    let bad = show.forward(
        show.owner.as_ref().unwrap(),
        &request(json!({"project_id":"../x","task_id":"t"})),
        None,
    );
    assert!(bad.is_err(), "path params are plain identifiers");
}

#[test]
fn forwarding_versioned_and_graph_requests_includes_protocol_metadata() {
    let r = Registry::new(&actions()).unwrap();
    let rid = Uuid::from_u128(1);
    let binding = json!({"attempt_id":"a"});
    let ask = r.get("question.ask").unwrap();
    let f = ask
        .forward(
            ask.agent.as_ref().unwrap(),
            &request(json!({"operation_id":"o","question":"q?"})),
            None,
        )
        .unwrap();
    assert_eq!(
        f.body.unwrap(),
        json!({"api_version":1,"operation_id":"o","question":"q?"})
    );
    let search = r.get("knowledge.search").unwrap();
    let f = search
        .forward(
            search.agent.as_ref().unwrap(),
            &request(json!({"text":"release"})),
            Some(AgentRequest {
                binding: &binding,
                request_id: rid,
            }),
        )
        .unwrap();
    assert_eq!(
        f.body.unwrap(),
        json!({"api_version":1,"request_id":rid,"binding":binding,"query":{"kind":"search","text":"release","kind_filter":null,"limit":20,"cursor":null}})
    );
}

#[test]
fn forwarding_an_action_preserves_identity_and_requires_a_subject() {
    let r = Registry::new(&actions()).unwrap();
    let create = r.get("task.create").unwrap();
    let op = Uuid::from_u128(3);
    let mut request = request(json!({"title":"x"}));
    request.operation_id = Some(op);
    request.subject = Some(json!({"type":"project","id":"p","revision":"4"}));
    let f = create
        .forward(create.owner.as_ref().unwrap(), &request, None)
        .unwrap();
    assert_eq!((f.method, f.uri.as_str()), ("POST", "/api/v1/actions"));
    let body = f.body.unwrap();
    assert_eq!(
        (body["kind"].clone(), body["operation_id"].clone()),
        (json!("task.create"), json!(op))
    );
    // The payload always carries the operation ID.
    assert_eq!(body["payload"], json!({"title":"x","operation_id":op}));
    request.subject = None;
    assert!(
        create
            .forward(create.owner.as_ref().unwrap(), &request, None)
            .is_err()
    );
}

#[test]
fn document_lists_every_command_with_digests() {
    let r = Registry::new(&actions()).unwrap();
    let schemas: BTreeMap<String, Value> = actions()
        .iter()
        .map(|a| {
            (
                a.kind.to_string(),
                json!({"type":"object","additionalProperties":false}),
            )
        })
        .collect();
    let doc = document(&r, &schemas);
    let commands = doc["commands"].as_array().unwrap();
    assert_eq!(commands.len(), r.commands().len());
    let whoami = commands.iter().find(|c| c["name"] == "whoami").unwrap();
    assert_eq!(whoami["grant"], Value::Null);
    assert!(whoami["principals"]["agent"].is_object());
    for c in commands {
        for (_, p) in c["principals"].as_object().unwrap() {
            assert!(p["params_digest"].as_str().unwrap().starts_with("sha256:"));
        }
    }
}

#[test]
fn reviewed_routes_parse_and_are_not_also_commands() {
    let r = Registry::new(&actions()).unwrap();
    let reviewed = routes::reviewed();
    assert!(!reviewed.is_empty());
    let mut seen = std::collections::BTreeSet::new();
    for route in &reviewed {
        assert!(seen.insert(route.path.clone()), "duplicate {}", route.path);
        assert!(
            !route.note.trim().is_empty(),
            "{} needs a review note",
            route.path
        );
        if route.class != routes::Class::Command {
            let served = r.commands().iter().any(|c| {
                [&c.owner, &c.supervisor, &c.agent]
                    .into_iter()
                    .flatten()
                    .any(|x| x.path == route.path && x.body != Body::Local)
            });
            assert!(
                !served,
                "{} is a command route; drop it from routes.json",
                route.path
            );
        }
    }
}

struct ScopedTaskReads {
    registry: Registry,
    project: Uuid,
    own: Uuid,
    grants: aq_agent_grants::GrantSet,
}

impl ScopedTaskReads {
    fn new() -> Self {
        use aq_agent_grants::{Grant, GrantSet, Scope};
        Self {
            registry: Registry::new(&actions()).unwrap(),
            project: Uuid::from_u128(7),
            own: Uuid::from_u128(8),
            grants: GrantSet::new(vec![
                Grant::new("task.read", Scope::TaskSubtree),
                Grant::new("comment.write", Scope::TaskSubtree),
            ])
            .unwrap(),
        }
    }
    fn run(
        &self,
        name: &str,
        params: Value,
        relation: aq_agent_grants::Relation,
    ) -> (
        aq_agent_grants::Decision,
        aq_agent_grants::Target,
        Result<Value, BuildError>,
    ) {
        let spec = self.registry.get(name).unwrap();
        let mut request = request(params);
        let (decision, target) = authorize(
            spec,
            &mut request.params,
            &self.grants,
            AgentScope {
                holder: aq_agent_grants::Holder {
                    project: self.project,
                },
                own_task: self.own,
                relation,
            },
        );
        let binding = json!({"attempt_id":"a"});
        let forwarded = spec.forward(
            spec.agent.as_ref().unwrap(),
            &request,
            Some(AgentRequest {
                binding: &binding,
                request_id: Uuid::from_u128(1),
            }),
        );
        (
            decision,
            target,
            forwarded.map(|f| f.body.unwrap()["query"].clone()),
        )
    }
}

#[test]
fn agent_task_reads_are_scoped_graph_reads_of_the_named_task() {
    use aq_agent_grants::{Decision, Relation, Target};
    let fixture = ScopedTaskReads::new();
    let (project, own, other) = (fixture.project, fixture.own, Uuid::from_u128(9));
    // Omitted: the attempt's own task, sent as the graph node.
    let (d, t, q) = fixture.run("task.show", json!({}), Relation::Other);
    assert!(matches!(d, Decision::Allow(_)));
    assert_eq!(
        t,
        Target::Task {
            project,
            relation: Relation::Own
        }
    );
    assert_eq!(q.unwrap(), json!({"kind":"get","node_id":own}));
    // Another task: its resolved relation decides the scope.
    let (d, _, _) = fixture.run("task.show", json!({"task_id":other}), Relation::Other);
    assert!(matches!(d, Decision::Deny(r) if r.code == aq_agent_grants::RefusalCode::ScopeDenied));
    let (d, _, q) = fixture.run(
        "task.children",
        json!({"task_id":other,"project_id":project}),
        Relation::Descendant(1),
    );
    assert!(matches!(d, Decision::Allow(_)));
    assert_eq!(
        q.unwrap(),
        json!({"kind":"relationships","node_id":other,"direction":"outgoing","edge_types":["parent-child"],"limit":64,"cursor":null})
    );
    let (_, _, q) = fixture.run("task.history", json!({"limit":5}), Relation::Other);
    assert_eq!(
        q.unwrap(),
        json!({"kind":"history","node_id":own,"limit":5,"cursor":null})
    );
}

#[test]
fn task_and_comment_scopes_refuse_unrelated_targets() {
    use aq_agent_grants::{Decision, Relation, Target};
    let fixture = ScopedTaskReads::new();
    let rid = Uuid::from_u128(1);
    // Another project is outside every agent scope but an owner override.
    let (d, t, _) = fixture.run(
        "task.show",
        json!({"project_id":Uuid::from_u128(5)}),
        Relation::Own,
    );
    assert!(matches!(d, Decision::Deny(_)));
    assert_eq!(t, Target::Project(Uuid::from_u128(5)));
    // A comment the caller did not write resolves outside every scope.
    let c = json!({"comment_id":Uuid::from_u128(4),"expected_revision":"1","operation_id":rid});
    let (d, _, _) = fixture.run("task.comment.delete", c.clone(), Relation::Other);
    assert!(matches!(d, Decision::Deny(r) if r.code == aq_agent_grants::RefusalCode::ScopeDenied));
    let (d, _, _) = fixture.run("task.comment.delete", c, Relation::Own);
    assert!(matches!(d, Decision::Allow(_)));
    let (d, _, _) = fixture.run(
        "task.comment.edit",
        json!({"comment_id":"x"}),
        Relation::Own,
    );
    assert!(
        matches!(d, Decision::Deny(r) if r.code == aq_agent_grants::RefusalCode::InvalidRequest)
    );
}

#[test]
fn discovery_agrees_with_task_grants() {
    let fixture = ScopedTaskReads::new();
    let r = fixture.registry;
    let grants = fixture.grants;
    // Discovery agrees with the check.
    let names = r.agent_commands(&grants);
    for n in [
        "task.show",
        "task.children",
        "task.history",
        "task.comment.edit",
    ] {
        assert!(names.contains(&n.to_string()), "{n}");
    }
    assert!(!names.contains(&"comment.list".to_string()));
    assert_eq!(
        available(
            r.get("task.show").unwrap(),
            Some(Principal::Agent),
            Some(&grants)
        ),
        Ok(Some("task:subtree".into()))
    );
    assert_eq!(
        available(
            r.get("task.list").unwrap(),
            Some(Principal::Agent),
            Some(&grants)
        ),
        Err(aq_agent_grants::RefusalCode::NotAvailable)
    );
}

#[test]
fn a_task_read_must_have_read_a_task() {
    let r = Registry::new(&actions()).unwrap();
    let show = r.get("task.show").unwrap();
    let node = |kind: &str| json!({"result":{"kind":"get","node":{"kind":kind}}});
    assert!(agent_result_ok(show, &node("task")));
    assert!(!agent_result_ok(show, &node("knowledge")));
    let history = r.get("task.history").unwrap();
    let items =
        json!({"result":{"kind":"history","items":[{"node":null},{"node":{"kind":"knowledge"}}]}});
    assert!(!agent_result_ok(history, &items));
    // Other graph reads are the knowledge grant's and pass unchanged.
    assert!(agent_result_ok(
        r.get("knowledge.show").unwrap(),
        &node("knowledge")
    ));
}

/// Every GET command route, with its command name.
fn query_routes() -> Vec<(&'static str, Route)> {
    let r = Registry::new(&actions()).unwrap();
    r.commands()
        .iter()
        .flat_map(|c| {
            [c.owner, c.supervisor, c.agent]
                .into_iter()
                .flatten()
                .filter(|route| route.body == Body::Query)
                .map(|route| (c.name, route))
        })
        .collect()
}

#[test]
fn every_get_route_declares_its_query_and_publishes_a_closed_schema() {
    let routes = query_routes();
    assert!(routes.len() >= 60);
    for (name, route) in routes {
        assert_eq!(route.params, Params::Path, "{name}");
        let declared = route
            .query()
            .unwrap_or_else(|| panic!("{name}: declare the query of {} in queries.rs", route.path));
        let schema = params_schema(&route, &BTreeMap::new(), name);
        assert_eq!(schema["additionalProperties"], false, "{name}");
        let path: Vec<&str> = route.segments().map(|(_, p)| p).collect();
        let mut seen = std::collections::BTreeSet::new();
        for q in declared {
            let s: Value = serde_json::from_str(q.schema)
                .unwrap_or_else(|_| panic!("{name}: {} schema is not JSON", q.name));
            assert!(
                s.get("type").is_some() || s.get("enum").is_some(),
                "{name}: {}",
                q.name
            );
            assert!(
                seen.insert(q.name) && !path.contains(&q.name),
                "{name}: {}",
                q.name
            );
            assert_eq!(schema["properties"][q.name], s, "{name}: {}", q.name);
            let required = schema["required"].as_array().unwrap();
            assert_eq!(
                required.contains(&json!(q.name)),
                q.required,
                "{name}: {}",
                q.name
            );
        }
        assert_eq!(
            schema["properties"].as_object().unwrap().len(),
            path.len() + declared.len(),
            "{name}"
        );
    }
}

#[test]
fn published_self_healing_commands_match_the_registry() {
    let registry = Registry::new(&actions()).unwrap();
    let generated = document(&registry, &BTreeMap::new());
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/commands/v1/commands.json"
    );
    let mut published: Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let regenerate = std::env::var_os("AQ_REGENERATE_COMMANDS").is_some();
    let entries = published["commands"].as_array_mut().unwrap();
    for name in [
        "server.deploy",
        "server.logs",
        "task.dependency.report",
        "task.workspace.delivery.attest",
        "task.workspace.delivery.show",
        "worker.rollout.show",
        "worker.rollout.start",
        "worker.slot.recover",
    ] {
        let spec = registry.get(name).unwrap();
        if name == "task.dependency.report" {
            assert!(spec.agent.is_some());
        } else {
            assert!(spec.agent.is_none());
            assert!(spec.owner.is_some());
            assert!(spec.supervisor.is_some());
        }
        let entry = generated["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|command| command["name"] == name)
            .unwrap();
        if regenerate {
            entries.retain(|command| command["name"] != name);
            entries.push(entry.clone());
        } else {
            assert!(entries.contains(entry), "{name}");
        }
    }
    if regenerate {
        entries.sort_by_key(|entry| entry["name"].as_str().unwrap().to_owned());
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&published).unwrap()),
        )
        .unwrap();
    }
}

#[test]
fn supervisor_reads_declare_the_owner_query() {
    let r = Registry::new(&actions()).unwrap();
    for c in r.commands() {
        let (Some(owner), Some(supervisor)) = (c.owner, c.supervisor) else {
            continue;
        };
        let both_queries = (owner.body, supervisor.body) == (Body::Query, Body::Query);
        if both_queries && supervisor.path.ends_with(owner.path) {
            assert_eq!(owner.query(), supervisor.query(), "{}", c.name);
        }
    }
}

#[test]
fn a_supervisor_reads_evidence_through_the_owner_bridge() {
    let r = Registry::new(&actions()).unwrap();
    for (name, path) in [
        ("result.list", "/v1/supervisor/owner/api/human/results"),
        ("result.feed", "/v1/supervisor/owner/api/v1/results"),
        (
            "result.show",
            "/v1/supervisor/owner/api/human/results/{id}/revisions/{revision}",
        ),
        (
            "result.detail",
            "/v1/supervisor/owner/api/v1/results/{id}/revisions/{revision}",
        ),
        (
            "attempt.show",
            "/v1/supervisor/owner/api/execution/attempts/{id}",
        ),
    ] {
        let c = r.get(name).unwrap();
        let (owner, supervisor) = (c.owner.unwrap(), c.supervisor.unwrap());
        assert_eq!(supervisor.path, path, "{name}");
        assert_eq!(supervisor.method, "GET", "{name}");
        assert_eq!(supervisor.rename, owner.rename, "{name}");
    }
}

#[test]
fn forward_refuses_an_undeclared_query_param() {
    let r = Registry::new(&actions()).unwrap();
    let req = |params: Value| CommandRequest {
        params: params.as_object().unwrap().clone(),
        ..Default::default()
    };
    let p = Uuid::from_u128(2);
    for name in ["task.show", "task.list"] {
        let c = r.get(name).unwrap();
        for route in [c.owner.as_ref().unwrap(), c.supervisor.as_ref().unwrap()] {
            let refused = c.forward(
                route,
                &req(json!({"project_id":p,"task_id":"t-1","bogus":1})),
                None,
            );
            assert_eq!(refused, Err(BuildError("unknown param")), "{name}");
        }
    }
    let list = r.get("task.list").unwrap();
    let f = list
        .forward(
            list.owner.as_ref().unwrap(),
            &req(json!({"project_id":p,"limit":5})),
            None,
        )
        .unwrap();
    assert_eq!(f.uri, format!("/api/human/projects/{p}/tasks?limit=5"));
    let labelled = list
        .forward(
            list.owner.as_ref().unwrap(),
            &req(json!({"project_id":p,"label":"group:alpha"})),
            None,
        )
        .unwrap();
    assert_eq!(
        labelled.uri,
        format!("/api/human/projects/{p}/tasks?label=group%3Aalpha")
    );
    // Knowledge lists take no label.
    let knowledge = r.get("knowledge.list").unwrap();
    let refused = knowledge.forward(
        knowledge.owner.as_ref().unwrap(),
        &req(json!({"project_id":p,"label":"group:alpha"})),
        None,
    );
    assert_eq!(refused, Err(BuildError("unknown param")));
}

#[test]
fn label_progress_is_an_owner_only_read_of_the_owner_route() {
    let r = Registry::new(&actions()).unwrap();
    let c = r.get("task.label_progress").unwrap();
    assert!(c.owner_only());
    assert_eq!(c.kind, Kind::Read);
    // Like other owner reads: no agent route; supervisors only through the owner bridge.
    assert!(c.agent.is_none());
    assert_eq!(c.cli(), ["task", "label-progress"]);
    let route = c.owner.as_ref().unwrap();
    let req = |params: Value| CommandRequest {
        params: params.as_object().unwrap().clone(),
        ..Default::default()
    };
    let f = c
        .forward(
            route,
            &req(json!({"label_prefix":"group:","open_only":true,"limit":100})),
            None,
        )
        .unwrap();
    assert_eq!(
        f.uri,
        "/api/human/work/label-progress?label_prefix=group%3A&limit=100&open_only=true"
    );
    let schema = params_schema(route, &BTreeMap::new(), c.name);
    let properties = schema["properties"].as_object().unwrap();
    let names: Vec<&str> = properties.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        ["label", "label_prefix", "limit", "open_only", "project_id"]
    );
    assert_eq!(schema["required"], json!([]));
    let refused = c.forward(route, &req(json!({"workspace_ids":[]})), None);
    assert_eq!(refused, Err(BuildError("unknown param")));
}

#[test]
fn label_durations_is_an_owner_only_read_of_one_project_and_label() {
    let r = Registry::new(&actions()).unwrap();
    let c = r.get("task.label_durations").unwrap();
    assert!(c.owner_only());
    assert_eq!(c.kind, Kind::Read);
    assert!(c.agent.is_none());
    assert_eq!(c.cli(), ["task", "label-durations"]);
    let route = c.owner.as_ref().unwrap();
    let project = "00000000-0000-0000-0000-000000000001";
    let req = |params: Value| CommandRequest {
        params: params.as_object().unwrap().clone(),
        ..Default::default()
    };
    let f = c
        .forward(
            route,
            &req(json!({"project_id":project,"label":"group:alpha"})),
            None,
        )
        .unwrap();
    assert_eq!(
        f.uri,
        format!("/api/human/work/label-durations?label=group%3Aalpha&project_id={project}")
    );
    let schema = params_schema(route, &BTreeMap::new(), c.name);
    assert_eq!(schema["required"], json!(["project_id", "label"]));
    let refused = c.forward(route, &req(json!({"label_prefix":"group:"})), None);
    assert_eq!(refused, Err(BuildError("unknown param")));
}

#[test]
fn project_durations_is_published_as_a_project_scoped_read() {
    let registry = Registry::new(&actions()).unwrap();
    let command = registry.get("task.project_durations").unwrap();
    assert!(command.owner_only());
    assert_eq!(command.grant, Some("dashboard.read"));
    assert_eq!(command.target, TargetRule::Project("project_id"));
    assert_eq!(command.kind, Kind::Read);
    assert!(command.agent.is_none());
    assert!(command.supervisor.is_some());
    assert_eq!(command.cli(), ["task", "project-durations"]);
    let route = command.owner.as_ref().unwrap();
    let project_id = Uuid::from_u128(1);
    let req = |params: Value| CommandRequest {
        params: params.as_object().unwrap().clone(),
        ..Default::default()
    };
    let forwarded = command
        .forward(route, &req(json!({"project_id":project_id})), None)
        .unwrap();
    assert_eq!(
        forwarded.uri,
        format!("/api/human/work/project-durations?project_id={project_id}")
    );
    let schema = params_schema(route, &BTreeMap::new(), command.name);
    assert_eq!(schema["required"], json!(["project_id"]));
    assert_eq!(
        command.forward(
            route,
            &req(json!({"project_id":project_id,"label":"*"})),
            None
        ),
        Err(BuildError("unknown param"))
    );

    let generated = document(&registry, &BTreeMap::new());
    let published: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json")).unwrap();
    let entry = |value: Value| {
        value["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == command.name)
            .unwrap()
            .clone()
    };
    let mut expected = entry(published);
    if command.supervisor.is_none() {
        expected["principals"]
            .as_object_mut()
            .unwrap()
            .remove("supervisor");
    }
    assert_eq!(entry(generated), expected);
}

fn action_registry() -> Registry {
    let kinds = [
        ("task.cancel", "task.cancel"),
        ("worker.revoke", "worker.control"),
        ("swarm.availability.set", "swarm.availability"),
        ("feedback.link", "result.comment"),
    ];
    let mut all = actions();
    for (kind, grant) in kinds {
        all.push(ActionSpec {
            kind,
            grant,
            target: TargetRule::Subject,
        });
    }
    Registry::new(&all).unwrap()
}

fn build_action(name: &str, params: Value, subject: Option<Value>) -> Result<Value, BuildError> {
    let r = action_registry();
    let op = Uuid::from_u128(7);
    let c = r.get(name).unwrap();
    let request = CommandRequest {
        operation_id: Some(op),
        subject,
        params: params.as_object().unwrap().clone(),
        ..Default::default()
    };
    c.forward(c.owner.as_ref().unwrap(), &request, None)
        .map(|f| f.body.unwrap())
}

#[test]
fn an_action_subject_follows_from_its_params() {
    let op = Uuid::from_u128(7);
    // An id the payload does not have is taken out of it.
    let b = build_action(
        "task.cancel",
        json!({"task_id":"t","project_id":"p","expected_version":"7"}),
        None,
    )
    .unwrap();
    assert_eq!(b["subject"], json!({"type":"task","id":"t","revision":"7"}));
    assert_eq!(b["expected_versions"], json!({"task":"7"}));
    assert_eq!(
        b["payload"],
        json!({"project_id":"p","expected_version":"7","operation_id":op})
    );
    // An id the payload has stays; no revision means no expected version.
    let b = build_action("worker.revoke", json!({"machine":"desktop"}), None).unwrap();
    assert_eq!(b["subject"], json!({"type":"machine","id":"desktop"}));
    assert_eq!(b["expected_versions"], json!({}));
    assert_eq!(b["payload"], json!({"machine":"desktop","operation_id":op}));
    let b = build_action("swarm.availability.set", json!({"available":true}), None).unwrap();
    assert_eq!(
        b["subject"],
        json!({"type":"swarm","id":"owner-availability"})
    );
    // A numeric revision is sent as its decimal string, under the kind's key.
    let b = build_action(
        "decision.resolve",
        json!({"decision_id":"d","expected_decision_revision":4}),
        None,
    )
    .unwrap();
    assert_eq!(
        b["subject"],
        json!({"type":"decision","id":"d","revision":"4"})
    );
    let b = build_action(
        "feedback.link",
        json!({"result_id":"r","expected_version":"2"}),
        None,
    )
    .unwrap();
    assert_eq!(b["expected_versions"], json!({"thread":"2"}));
}

#[test]
fn an_explicit_action_subject_overrides_the_derived_subject() {
    // An explicit subject is sent as given and the params are left alone.
    let given = json!({"type":"task","id":"other","revision":"9"});
    let b = build_action(
        "task.cancel",
        json!({"project_id":"p","expected_version":"9"}),
        Some(given.clone()),
    )
    .unwrap();
    assert_eq!(
        (b["subject"].clone(), b["expected_versions"].clone()),
        (given, json!({}))
    );
    // Without the id or the version nothing is built.
    assert!(build_action("task.cancel", json!({"expected_version":"7"}), None).is_err());
    assert!(build_action("task.cancel", json!({"task_id":"t"}), None).is_err());
}

#[test]
fn the_registry_publishes_action_subject_rules() {
    let r = action_registry();
    // The published entry says how.
    let doc = document(&r, &BTreeMap::new());
    let entry = doc["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "task.cancel")
        .unwrap();
    assert_eq!(
        entry["principals"]["owner"]["subject"],
        json!({"type":"task","id_param":"task_id","id_param_schema":{"type":"string","format":"uuid"},
            "revision_param":"expected_version","version_key":"task"})
    );
}

fn owner_mutation(name: &str, params: Value, reason: Option<&str>) -> Forward {
    let r = Registry::new(&actions()).unwrap();
    let op = Uuid::from_u128(9);
    let c = r.get(name).unwrap();
    assert!(
        c.kind == Kind::Mutation && c.owner_only() && c.agent.is_none(),
        "{name}"
    );
    let request = CommandRequest {
        operation_id: Some(op),
        reason: reason.map(str::to_owned),
        params: params.as_object().unwrap().clone(),
        ..Default::default()
    };
    c.forward(c.owner.as_ref().unwrap(), &request, None)
        .unwrap()
}

#[test]
fn route_backed_owner_mutations_fill_the_path_and_send_the_rest() {
    let op = Uuid::from_u128(9);
    // The request's operation ID and reason reach a body that takes them.
    let f = owner_mutation("attempt.cancel", json!({"attempt_id":"a-1"}), Some("stuck"));
    assert_eq!(
        (f.method, f.uri.as_str()),
        ("POST", "/api/execution/attempts/a-1/cancel")
    );
    assert_eq!(f.body.unwrap(), json!({"operation_id":op,"reason":"stuck"}));
    // Params win over the request's.
    let f = owner_mutation(
        "attempt.cancel",
        json!({"attempt_id":"a-1","operation_id":"mine","reason":"given"}),
        Some("other"),
    );
    assert_eq!(
        f.body.unwrap(),
        json!({"operation_id":"mine","reason":"given"})
    );
    // A body that takes neither gets neither: recover's must be `{}`.
    let f = owner_mutation("operation.recover", json!({"operation":"o-1"}), Some("why"));
    assert_eq!(f.uri, "/api/human/operations/o-1/recover");
    assert_eq!(f.body.unwrap(), json!({}));
}

#[test]
fn playbook_owner_mutations_forward_the_declared_method_and_path() {
    // A route that is a PUT or a DELETE is forwarded as one.
    let f = owner_mutation(
        "playbook.source.edit",
        json!({"source_id":"routing","markdown":"# m","expected_revision":3}),
        Some("why"),
    );
    assert_eq!(
        (f.method, f.uri.as_str()),
        ("PUT", "/api/playbooks/sources/routing/markdown")
    );
    // The edit takes the request's operation ID, so a retry replays it.
    assert_eq!(
        f.body.unwrap(),
        json!({"markdown":"# m","expected_revision":3,"operation_id":Uuid::from_u128(9)})
    );
    let f = owner_mutation(
        "playbook.source.remove",
        json!({"source_id":"routing"}),
        None,
    );
    assert_eq!(
        (f.method, f.uri.as_str()),
        ("DELETE", "/api/playbooks/sources/routing")
    );
    assert_eq!(f.body.unwrap(), json!({}));
    // Two commands on one handler keep their own paths: it reads the path.
    let event = Uuid::from_u128(7);
    for (name, tail) in [
        ("playbook.event.retry", "retry"),
        ("playbook.event.hold", "hold"),
    ] {
        let f = owner_mutation(name, json!({"event_id":event}), None);
        assert_eq!(
            (f.method, f.uri),
            ("POST", format!("/api/playbooks/events/{event}/{tail}"))
        );
        assert_eq!(f.body.unwrap(), json!({}));
    }
}

#[test]
fn owner_mutation_schemas_require_their_path_parameters() {
    let r = Registry::new(&actions()).unwrap();
    // Each such schema is closed, names its path params and requires them.
    for c in r.commands() {
        let inline = |o: &Route| o.body == Body::Params && matches!(o.params, Params::Inline(_));
        let Some(route) = c.owner.filter(inline) else {
            continue;
        };
        let schema = params_schema(&route, &BTreeMap::new(), c.name);
        assert_eq!(schema["additionalProperties"], false, "{}", c.name);
        for (_, param) in route.segments() {
            assert!(
                schema["properties"].get(param).is_some(),
                "{}: {param}",
                c.name
            );
            assert!(
                schema["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(param)),
                "{}: {param}",
                c.name
            );
        }
    }
}

#[test]
fn owner_commands_follow_the_supervisor_route_policy() {
    let unbridged = [
        "observation.transport.recover",
        "provider.login.import",
        "project.workspace.decide",
        "project.workspace.requests",
        "task.workspace.request",
        "task.workspace.show",
    ];
    let kept = [
        "whoami",
        "operation.show",
        "task.create",
        "task.graph.create",
        "task.edit",
        "task.reprioritize",
        "task.role.set",
        "task.route.set",
        "task.route.clear",
        "task.dependency.add",
        "task.dependency.remove",
        "task.parent.set",
        "project.list",
        "session.supervisor.telemetry",
        "message.send",
        "message.inbox",
        "message.body",
        "message.ack",
        "settings.list",
        "settings.get",
        "settings.set",
    ];
    // Its own supervisor route admits only the global supervisor.
    #[cfg(feature = "research_loops")]
    let kept = [&kept[..], &["project.execution.set"]].concat();
    let r = Registry::new(&actions()).unwrap();
    for c in r.commands() {
        let Some(owner) = c.owner.filter(|o| o.body != Body::Local) else {
            continue;
        };
        // Workspace requests and decisions cross project boundaries. The
        // supervisor owner bridge only establishes its home project actor.
        if unbridged.contains(&c.name)
            || (cfg!(feature = "scoped_playbooks")
                && c.name.starts_with("playbook.source.")
                && c.kind == Kind::Mutation)
        {
            assert!(c.supervisor.is_none(), "{}", c.name);
            continue;
        }
        let supervisor = c.supervisor.unwrap_or_else(|| panic!("{}", c.name));
        if kept.contains(&c.name) {
            assert!(!supervisor.path.starts_with(OWNER_PREFIX), "{}", c.name);
            continue;
        }
        assert_eq!(
            supervisor.path,
            format!("{OWNER_PREFIX}{}", owner.path),
            "{}",
            c.name
        );
        assert_eq!(
            Route {
                path: owner.path,
                ..supervisor
            },
            owner,
            "{}",
            c.name
        );
    }
}

#[test]
fn publication_inspection_forwards_repository_and_optional_filters_for_owner_and_supervisor() {
    let registry = Registry::new(&actions()).unwrap();
    let command = registry.get("result.publication.show").unwrap();
    let project = Uuid::from_u128(1);
    let report = Uuid::from_u128(2);
    let repository = Uuid::from_u128(3);
    let after = Uuid::from_u128(4);
    let original = Uuid::from_u128(5);
    let revision = "a".repeat(64);
    let base = format!("/api/projects/{project}/results/{report}/revisions/{revision}/publication");
    assert_eq!(command.kind, Kind::Read);
    assert!(command.agent.is_none());
    for route in [command.owner, command.supervisor].into_iter().flatten() {
        let schema = params_schema(&route, &BTreeMap::new(), command.name);
        assert_eq!(schema["properties"]["repository_id"]["format"], "uuid");
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("repository_id"))
        );
        for key in ["after", "publication_operation_id"] {
            assert_eq!(schema["properties"][key]["format"], "uuid");
            assert!(!schema["required"].as_array().unwrap().contains(&json!(key)));
        }
        let prefix = if route == command.owner.unwrap() {
            ""
        } else {
            OWNER_PREFIX
        };
        for filters in [false, true] {
            let mut q = request(json!({"project_id":project,"report_id":report,
                "revision":revision,"repository_id":repository}));
            let query = if filters {
                q.params.insert("after".into(), json!(after));
                q.params
                    .insert("publication_operation_id".into(), json!(original));
                format!(
                    "after={after}&publication_operation_id={original}&repository_id={repository}"
                )
            } else {
                format!("repository_id={repository}")
            };
            let forwarded = command.forward(&route, &q, None).unwrap();
            assert_eq!(forwarded.method, "GET");
            assert_eq!(forwarded.uri, format!("{prefix}{base}?{query}"));
            assert!(forwarded.body.is_none());
            q.params.insert("force".into(), json!(true));
            assert!(command.forward(&route, &q, None).is_err());
        }
    }
    assert!(
        command.supervisor.is_some(),
        "preserve the scoped owner bridge"
    );

    let published: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json")).unwrap();
    let entry = published["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == command.name)
        .unwrap();
    assert_eq!(
        entry["principals"]["owner"]["params_schema"],
        params_schema(&command.owner.unwrap(), &BTreeMap::new(), command.name)
    );
}

#[test]
fn publication_recovery_exposes_only_scoped_owner_routes_and_keeps_the_original_identity() {
    let r = Registry::new(&actions()).unwrap();
    for name in [
        "result.publication.show",
        "result.publication.reconcile",
        "result.publication.redispatch",
        "result.publication.re_lease",
        "result.pull_request.open",
        "result.integration.check",
        "result.delivery.ancestry",
        "result.delivery.merged",
        "result.delivery.correction.show",
        "result.delivery.correction.accept",
        "result.delivery.overlap.show",
        "result.delivery.overlap.accept",
        "result.delivery.independent.show",
        "result.delivery.independent.accept",
    ] {
        let c = r.get(name).unwrap();
        assert!(c.agent.is_none(), "no agent mutation capability is added");
        assert!(
            c.owner.unwrap().path.starts_with(
                "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/"
            )
        );
    }
    let c = r.get("result.publication.reconcile").unwrap();
    let op = Uuid::from_u128(5);
    let original = Uuid::from_u128(6);
    let q = CommandRequest { operation_id:Some(op), params:json!({"project_id":Uuid::from_u128(1),"report_id":Uuid::from_u128(2),"revision":"a".repeat(64),"repository_id":Uuid::from_u128(3),"publication_operation_id":original}).as_object().unwrap().clone(),..Default::default() };
    let forwarded = c.forward(&c.owner.unwrap(), &q, None).unwrap();
    let body = forwarded.body.unwrap();
    assert_eq!(body["operation_id"], op.to_string());
    assert_eq!(body["publication_operation_id"], original.to_string());
    assert!(
        body.get("project_id").is_none(),
        "project is carried by the scoped path"
    );
    let schema = params_schema(c.owner.as_ref().unwrap(), &BTreeMap::new(), c.name);
    for key in ["force", "retry", "resolve", "release", "accept"] {
        assert!(schema["properties"].get(key).is_none());
    }
    // A redispatch names only the exact result, its repository and its own ID:
    // the dispatch it replaces and the lease are the server's, never the caller's.
    let c = r.get("result.publication.redispatch").unwrap();
    let owner = c.owner.unwrap();
    assert_eq!(owner.method, "POST");
    assert!(owner.path.ends_with("/publication/redispatch"));
    let schema = params_schema(&owner, &BTreeMap::new(), c.name);
    let mut keys: Vec<&str> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "operation_id",
            "project_id",
            "report_id",
            "repository_id",
            "revision"
        ]
    );
}

/// `result.list` narrows to one task (`task_id`) for the owner and the
/// supervisor read alike, as published (task 0890c907-cb15-4970-91bc-20261210e032).
#[test]
fn published_result_list_takes_a_task_filter() {
    let registry = Registry::new(&actions()).unwrap();
    let generated = document(&registry, &BTreeMap::new());
    let published: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json")).unwrap();
    let entry = |doc: &Value| {
        doc["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "result.list")
            .cloned()
            .unwrap()
    };
    assert_eq!(entry(&generated), entry(&published));
    for (principal, route) in entry(&generated)["principals"].as_object().unwrap() {
        let task = &route["params_schema"]["properties"]["task_id"];
        assert_eq!(task["format"], "uuid", "{principal}");
    }
}

#[test]
fn published_delivery_recovery_commands_match_the_scoped_registry() {
    let registry = Registry::new(&actions()).unwrap();
    let generated = document(&registry, &BTreeMap::new());
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/commands/v1/commands.json"
    );
    let mut published: Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let regenerate = std::env::var_os("AQ_REGENERATE_COMMANDS").is_some();
    for name in [
        "result.publication.re_lease",
        "result.pull_request.open",
        "result.delivery.merged",
        "result.delivery.overlap.show",
        "result.delivery.overlap.accept",
        "result.delivery.independent.show",
        "result.delivery.independent.accept",
    ] {
        let entry = |doc: &Value| {
            doc["commands"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["name"] == name)
                .cloned()
                .unwrap()
        };
        let expected = entry(&generated);
        if regenerate {
            let current = published["commands"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|command| command["name"] == name)
                .unwrap();
            *current = expected.clone();
        }
        assert_eq!(expected, entry(&published));
    }
    if regenerate {
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&published).unwrap()),
        )
        .unwrap();
    }
}

/// Task aaa2b304: the delivery hold commands, including the settlement of
/// a retained result, are published whole (`AQ_REGENERATE_COMMANDS=1`
/// rewrites them and adds a missing one in name order).
#[test]
fn published_delivery_hold_commands_match_the_registry() {
    let registry = Registry::new(&actions()).unwrap();
    let generated = document(&registry, &BTreeMap::new());
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/commands/v1/commands.json"
    );
    let mut published: Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let regenerate = std::env::var_os("AQ_REGENERATE_COMMANDS").is_some();
    for name in [
        "task.delivery.hold",
        "task.delivery.release",
        "task.delivery.settle",
        "task.delivery.show",
    ] {
        let expected = generated["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} is not in the registry"));
        let commands = published["commands"].as_array_mut().unwrap();
        if regenerate {
            match commands.iter_mut().find(|c| c["name"] == name) {
                Some(current) => *current = expected.clone(),
                None => {
                    let at = commands
                        .iter()
                        .position(|c| c["name"].as_str().unwrap() > name)
                        .unwrap_or(commands.len());
                    commands.insert(at, expected.clone());
                }
            }
        }
        let entry = commands.iter().find(|c| c["name"] == name);
        assert_eq!(entry, Some(&expected), "{name}");
    }
    let settle = registry.get("task.delivery.settle").unwrap();
    assert_eq!(settle.kind, Kind::Mutation);
    assert_eq!(settle.grant, Some("project.admin"));
    if regenerate {
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&published).unwrap()),
        )
        .unwrap();
    }
}

#[test]
fn workspace_commands_accept_attempt_grants_for_the_callers_task() {
    use aq_agent_grants::{
        Decision, Grant, GrantSet, Holder, RefusalCode, Relation, Scope, Target,
    };
    let registry = Registry::new(&actions()).unwrap();
    let project = Uuid::from_u128(1);
    let own_task = Uuid::from_u128(2);
    for name in [
        "task.workspace.targets",
        "task.workspace.request",
        "task.workspace.withdraw",
    ] {
        let spec = registry.get(name).unwrap();
        for (scope, allowed) in [
            (Scope::TaskSelf, true),
            (Scope::TaskSubtree, true),
            (Scope::ProjectSelf, true),
            (Scope::Project(project), true),
            (Scope::Project(Uuid::from_u128(3)), false),
            (Scope::AttemptSelf, true),
        ] {
            let grants = GrantSet::new(vec![Grant::new(
                aq_agent_grants::op::WORKSPACE_REQUEST,
                scope,
            )])
            .unwrap();
            let (decision, target) = authorize(
                spec,
                &mut Map::new(),
                &grants,
                AgentScope {
                    holder: Holder { project },
                    own_task,
                    relation: Relation::Other,
                },
            );
            assert_eq!(target, Target::AttemptTask(project));
            match decision {
                Decision::Allow(_) => assert!(allowed, "{name} {scope}"),
                Decision::Deny(refusal) => {
                    assert!(!allowed, "{name} {scope}: {refusal:?}");
                    assert_eq!(refusal.code, RefusalCode::ScopeDenied);
                }
            }
        }
    }
}

#[test]
fn workspace_commands_resolve_the_owner_paths_and_bind_the_reviewed_pin() {
    let registry = Registry::new(&actions()).unwrap();
    let targets = registry.get("task.workspace.targets").unwrap();
    assert_eq!(targets.kind, Kind::Read);
    assert_eq!(targets.grant, Some(aq_agent_grants::op::WORKSPACE_REQUEST));
    assert_eq!(targets.target, TargetRule::AttemptTask);
    assert!(targets.owner.is_none() && targets.supervisor.is_none());
    assert_eq!(targets.agent.unwrap().path, "/v1/agent/workspace/targets");
    let request = registry.get("task.workspace.request").unwrap();
    assert!(request.supervisor.is_none());
    assert_eq!(request.agent.unwrap().path, "/v1/agent/workspace/request");
    let params = CommandRequest {
        params: json!({"home_project_id":"home","task_id":"task","target_project_id":"target","access":"write"})
            .as_object()
            .unwrap()
            .clone(),
        ..Default::default()
    };
    let forwarded = request
        .forward(&request.owner.unwrap(), &params, None)
        .unwrap();
    assert_eq!(forwarded.uri, "/api/projects/home/tasks/task/workspace");
    assert_eq!(
        forwarded.body,
        Some(json!({"target_project_id":"target","access":"write"}))
    );

    let batch = json!([{"target_project_id":"target","access":"read"},{"service":"postgres"}]);
    for (principal, input, path) in [
        (
            Principal::Owner,
            json!({"home_project_id":"home","task_id":"task","workspace":batch}),
            "/api/projects/home/tasks/task/workspace",
        ),
        (
            Principal::Agent,
            json!({"workspace":batch}),
            "/v1/agent/workspace/request",
        ),
    ] {
        let forwarded = request
            .forward(
                request.route(principal).unwrap(),
                &CommandRequest {
                    params: input.as_object().unwrap().clone(),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(forwarded.uri, path);
        assert_eq!(forwarded.body, Some(json!({"workspace":batch})));
    }

    let decided = owner_mutation(
        "project.workspace.decide",
        json!({"home_project_id":"home","task_id":"task","target_project_id":"target",
            "decision":"approved","project_revision":5,"commit_oid":"abc","access":"write"}),
        None,
    );
    assert_eq!(
        decided.uri,
        "/api/projects/target/workspace-requests/home/task/decision"
    );
    assert_eq!(
        decided.body,
        Some(
            json!({"decision":"approved","project_revision":5,"commit_oid":"abc","access":"write"})
        )
    );
    for (name, path) in [
        (
            "task.workspace.show",
            "/api/projects/home/tasks/task/workspace",
        ),
        (
            "project.workspace.requests",
            "/api/projects/target/workspace-requests",
        ),
    ] {
        let command = registry.get(name).unwrap();
        let body = if name == "task.workspace.show" {
            json!({"home_project_id":"home","task_id":"task"})
        } else {
            json!({"target_project_id":"target"})
        };
        let read = CommandRequest {
            params: body.as_object().unwrap().clone(),
            ..Default::default()
        };
        let forwarded = command
            .forward(&command.owner.unwrap(), &read, None)
            .unwrap();
        assert_eq!(forwarded.method, "GET");
        assert_eq!(forwarded.uri, path);
        assert!(command.agent.is_none() && command.supervisor.is_none());
    }
}

#[test]
fn global_supervisor_tools_are_owner_and_supervisor_only() {
    let r = Registry::new(&actions()).unwrap();
    for (name, method, suffix) in [
        ("supervisor.inspect", "GET", "inspect"),
        ("supervisor.nudge", "POST", "nudge"),
        ("supervisor.restart", "POST", "restart"),
    ] {
        let command = r.get(name).unwrap();
        assert!(command.agent.is_none());
        let owner = command.owner.unwrap();
        assert_eq!(owner.method, method);
        assert_eq!(owner.path, format!("/api/supervisors/{{id}}/{suffix}"));
        assert_eq!(
            command.supervisor.unwrap().path,
            format!("{OWNER_PREFIX}{}", owner.path)
        );
        let params = params_schema(&owner, &BTreeMap::new(), name);
        assert!(params.to_string().contains("conversation_id"));
        let conversation = Uuid::new_v4();
        let operation = Uuid::new_v4();
        let mut stated = json!({"conversation_id":conversation});
        if method == "POST" {
            stated["operation_id"] = json!(operation);
            if suffix == "restart" {
                stated["fresh"] = json!(true);
            } else {
                stated["body"] = json!("Check stuck work");
            }
        }
        let forwarded = command
            .forward(command.supervisor.as_ref().unwrap(), &request(stated), None)
            .unwrap();
        assert_eq!(
            forwarded.uri,
            format!("{OWNER_PREFIX}/api/supervisors/{conversation}/{suffix}")
        );
        if method == "POST" {
            let body = forwarded.body.unwrap();
            assert_eq!(body["operation_id"], json!(operation));
            assert!(
                body.get("conversation_id").is_none(),
                "path parameters do not reach the body"
            );
        } else {
            assert!(forwarded.body.is_none());
        }
    }
}

/// The dashboard supervisor Inbox, Actions and Notes tabs read these; each is
/// an owner GET on one conversation, published with its params schema.
#[test]
fn supervisor_pane_reads_are_owner_conversation_reads() {
    let r = Registry::new(&actions()).unwrap();
    let published: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json")).unwrap();
    let conversation = Uuid::new_v4();
    let message = Uuid::new_v4();
    for (name, suffix, paged) in [
        ("supervisor.inbox", "inbox".to_owned(), true),
        ("supervisor.inbox.body", format!("inbox/{message}"), false),
        ("supervisor.actions", "actions".to_owned(), true),
        ("supervisor.notes", "notes".to_owned(), false),
    ] {
        let command = r.get(name).unwrap();
        assert_eq!(command.kind, Kind::Read, "{name}");
        assert!(command.agent.is_none(), "{name}");
        let owner = command.owner.unwrap();
        assert_eq!(owner.method, "GET");
        let schema = params_schema(&owner, &BTreeMap::new(), name);
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("conversation_id")),
            "{name}: {schema}"
        );
        assert_eq!(
            schema["properties"].get("cursor").is_some(),
            paged,
            "{name}: {schema}"
        );
        let mut params = json!({"conversation_id":conversation});
        if name == "supervisor.inbox.body" {
            params["message_id"] = json!(message);
        }
        let forwarded = command.forward(&owner, &request(params), None).unwrap();
        assert_eq!(
            forwarded.uri,
            format!("/api/supervisors/{conversation}/{suffix}")
        );
        assert!(forwarded.body.is_none());
        let entry = published["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not in commands.json"));
        assert_eq!(
            entry["principals"]["owner"]["params_schema"], schema,
            "{name}"
        );
    }
    // The body read is the bounded continuation of a truncated inbox body.
    let body = r.get("supervisor.inbox.body").unwrap();
    let owner = body.owner.unwrap();
    let schema = params_schema(&owner, &BTreeMap::new(), "supervisor.inbox.body");
    assert_eq!(schema["properties"]["offset"]["minimum"], 0);
    assert_eq!(schema["properties"]["max_bytes"]["minimum"], 1024);
    assert_eq!(schema["properties"]["max_bytes"]["maximum"], 16384);
    let forwarded = body
        .forward(
            &owner,
            &request(json!({"conversation_id":conversation,"message_id":message,"offset":2048,"max_bytes":4096})),
            None,
        )
        .unwrap();
    let (path, query) = forwarded.uri.split_once('?').unwrap();
    assert_eq!(
        path,
        format!("/api/supervisors/{conversation}/inbox/{message}")
    );
    let mut query: Vec<_> = query.split('&').collect();
    query.sort_unstable();
    assert_eq!(query, ["max_bytes=4096", "offset=2048"]);
}

/// The published supervisor pane entries are the registry's, whole
/// (`AQ_REGENERATE_COMMANDS=1` rewrites them).
#[test]
fn published_supervisor_pane_commands_match_the_registry() {
    let registry = Registry::new(&actions()).unwrap();
    let generated = document(&registry, &BTreeMap::new());
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/commands/v1/commands.json"
    );
    let mut published: Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let regenerate = std::env::var_os("AQ_REGENERATE_COMMANDS").is_some();
    for name in ["supervisor.inbox", "supervisor.inbox.body"] {
        let command = generated["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|command| command["name"] == name)
            .unwrap();
        let entry = published["commands"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["name"] == name)
            .unwrap();
        if regenerate {
            *entry = command.clone();
        }
        assert_eq!(entry, command, "{name}");
    }
    if regenerate {
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&published).unwrap()),
        )
        .unwrap();
    }
}

/// `supervisor.activity` is a read of one conversation: the owner and, by
/// the bridge, the global supervisor and a project supervisor for its own.
#[test]
fn supervisor_activity_is_a_conversation_read() {
    let r = Registry::new(&actions()).unwrap();
    let command = r.get("supervisor.activity").unwrap();
    assert_eq!(command.kind, Kind::Read);
    assert_eq!(command.grant, Some("dashboard.read"));
    assert!(command.agent.is_none());
    let owner = command.owner.unwrap();
    assert_eq!(owner.method, "GET");
    assert_eq!(owner.path, "/api/supervisors/{id}/activity");
    let conversation = Uuid::new_v4();
    let forwarded = command
        .forward(
            &owner,
            &request(json!({"conversation_id":conversation})),
            None,
        )
        .unwrap();
    assert_eq!(
        forwarded.uri,
        format!("/api/supervisors/{conversation}/activity")
    );
    assert!(forwarded.body.is_none());
    assert_eq!(
        command.supervisor.unwrap().path,
        format!("{OWNER_PREFIX}{}", owner.path)
    );
}

#[test]
fn orphan_source_exports_command_reaches_owner_and_global_supervisor_only() {
    let registry = Registry::new(&actions()).unwrap();
    let command = registry.get("source.exports.orphans").unwrap();
    assert!(available(command, Some(Principal::Owner), None).is_ok());
    assert!(available(command, Some(Principal::Supervisor), None).is_ok());
    assert!(available(command, Some(Principal::Agent), None).is_err());
    assert_eq!(command.owner.unwrap().path, "/api/source-exports/orphans");
    if let Some(route) = command.supervisor {
        assert_eq!(
            route.path,
            "/v1/supervisor/owner/api/source-exports/orphans"
        );
    }
    assert_eq!(command.owner.unwrap().method, "POST");
    for params in [json!({}), json!({"dry_run": false})] {
        let forwarded = command
            .forward(&command.owner.unwrap(), &request(params.clone()), None)
            .unwrap();
        assert_eq!(forwarded.body, Some(params));
    }
}

#[test]
fn source_export_pressure_commands_name_one_project_and_one_exact_operation() {
    let registry = Registry::new(&actions()).unwrap();
    let (project, operation) = (Uuid::from_u128(7), Uuid::from_u128(8));
    let show = registry.get("source.exports.show").unwrap();
    assert_eq!(show.kind, Kind::Read);
    let reconcile = registry.get("source.export.reconcile").unwrap();
    assert_eq!(reconcile.kind, Kind::Mutation);
    for command in [show, reconcile] {
        assert!(available(command, Some(Principal::Owner), None).is_ok());
        assert!(available(command, Some(Principal::Agent), None).is_err());
        assert!(command.agent.is_none(), "{}", command.name);
    }
    let params = json!({"project_id": project, "operation_id": operation});
    let route = show.owner.unwrap();
    let forwarded = show
        .forward(&route, &request(json!({"project_id": project})), None)
        .unwrap();
    assert_eq!(
        (forwarded.method, forwarded.uri.as_str()),
        (
            "GET",
            format!("/api/projects/{project}/source-exports").as_str()
        )
    );
    assert!(
        show.forward(&route, &request(params.clone()), None)
            .is_err()
    );
    let route = reconcile.owner.unwrap();
    let forwarded = reconcile.forward(&route, &request(params), None).unwrap();
    assert_eq!(
        (forwarded.method, forwarded.uri.as_str()),
        (
            "POST",
            format!("/api/projects/{project}/source-exports/{operation}/reconcile").as_str()
        )
    );
    assert!(
        reconcile
            .forward(&route, &request(json!({"project_id": project})), None)
            .is_err(),
        "the exact operation is required"
    );
}

#[test]
fn credential_reload_command_reaches_owner_and_global_supervisor_with_its_operation_id() {
    let registry = Registry::new(&actions()).unwrap();
    let command = registry.get("provider.credential.reload").unwrap();
    assert_eq!(command.kind, Kind::Mutation);
    assert!(available(command, Some(Principal::Owner), None).is_ok());
    assert!(available(command, Some(Principal::Supervisor), None).is_ok());
    assert!(available(command, Some(Principal::Agent), None).is_err());
    let route = command.owner.unwrap();
    assert_eq!(
        (route.method, route.path),
        ("POST", "/api/provider-credentials/reload")
    );
    if let Some(route) = command.supervisor {
        assert_eq!(
            route.path,
            "/v1/supervisor/owner/api/provider-credentials/reload"
        );
    }
    let params = json!({"operation_id": Uuid::new_v4(), "credential": "codex@1", "revision": 3});
    let forwarded = command
        .forward(&route, &request(params.clone()), None)
        .unwrap();
    assert_eq!(forwarded.body, Some(params));
    let generated = document(&registry, &BTreeMap::new());
    let published: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json")).unwrap();
    let reload = |document: &Value| {
        document["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|command| command["name"] == "provider.credential.reload")
            .unwrap()
            .clone()
    };
    assert_eq!(reload(&generated), reload(&published));
}

#[test]
fn worker_capability_refresh_reaches_the_owner_and_the_global_supervisor_only() {
    let registry = Registry::new(&actions()).unwrap();
    let refresh = registry.get("worker.capabilities.refresh").unwrap();
    let show = registry.get("worker.capabilities.refresh.show").unwrap();
    assert_eq!((refresh.kind, show.kind), (Kind::Mutation, Kind::Read));
    for command in [refresh, show] {
        assert_eq!(command.grant, Some("worker.control"));
        assert!(command.owner_only() && command.agent.is_none());
        assert!(available(command, Some(Principal::Owner), None).is_ok());
        assert!(available(command, Some(Principal::Supervisor), None).is_ok());
        assert!(available(command, Some(Principal::Agent), None).is_err());
    }
    assert_eq!(refresh.cli(), ["worker", "capabilities", "refresh"]);
    let route = refresh.owner.unwrap();
    assert_eq!(
        (route.method, route.path),
        ("POST", "/api/worker-nodes/capabilities/refresh")
    );
    if let Some(route) = refresh.supervisor {
        assert_eq!(
            route.path,
            "/v1/supervisor/owner/api/worker-nodes/capabilities/refresh"
        );
    }
    let params = json!({"operation_id": Uuid::new_v4(), "node_id": Uuid::new_v4(),
        "reason": "stale environment list"});
    let forwarded = refresh
        .forward(&route, &request(params.clone()), None)
        .unwrap();
    assert_eq!(forwarded.body, Some(params));
    let operation = Uuid::new_v4();
    let read = show
        .forward(
            show.owner.as_ref().unwrap(),
            &request(json!({"operation_id": operation})),
            None,
        )
        .unwrap();
    assert_eq!(
        (read.method, read.uri),
        (
            "GET",
            format!("/api/worker-nodes/capabilities/refreshes/{operation}")
        )
    );
}

#[test]
fn project_delete_reaches_the_owner_and_the_global_supervisor_bridge_only() {
    let registry = Registry::new(&actions()).unwrap();
    let command = registry.get("project.delete").unwrap();
    assert_eq!(command.kind, Kind::Mutation);
    assert_eq!(command.grant, Some("project.admin"));
    assert!(command.owner_only());
    assert!(available(command, Some(Principal::Owner), None).is_ok());
    assert!(available(command, Some(Principal::Supervisor), None).is_ok());
    // An agent is refused; a project supervisor reaches the owner bridge,
    // which refuses the path (aq-supervisor-control `names_only`).
    assert!(available(command, Some(Principal::Agent), None).is_err());
    assert!(command.agent.is_none());
    // aq_discover uses this discovery response through the host's commands tool.
    for principal in [Principal::Owner, Principal::Supervisor, Principal::Agent] {
        let discovered = registry.discovery(Some(principal), None, false);
        assert_eq!(
            discovered["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["name"] == "project.delete"),
            principal == Principal::Owner || principal == Principal::Supervisor,
            "{principal:?}"
        );
    }
    let route = command.owner.unwrap();
    assert_eq!(
        (route.method, route.path),
        ("POST", "/api/projects/{id}/delete")
    );
    if let Some(route) = command.supervisor {
        assert_eq!(route.path, "/v1/supervisor/owner/api/projects/{id}/delete");
    }
    let schema = params_schema(&route, &BTreeMap::new(), command.name);
    for key in ["project_id", "operation_id", "expected_revision", "reason"] {
        assert!(
            schema["required"].as_array().unwrap().contains(&json!(key)),
            "{key}"
        );
    }
    let project = Uuid::new_v4();
    let params = json!({"project_id": project, "operation_id": Uuid::new_v4(),
        "expected_revision": 2, "reason": "retired"});
    let forwarded = command
        .forward(&route, &request(params.clone()), None)
        .unwrap();
    assert_eq!(forwarded.uri, format!("/api/projects/{project}/delete"));
    let mut body = params;
    body.as_object_mut().unwrap().remove("project_id");
    assert_eq!(forwarded.body, Some(body));
    let generated = document(&registry, &BTreeMap::new());
    let published: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json")).unwrap();
    let delete = |document: &Value| {
        document["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|command| command["name"] == "project.delete")
            .unwrap()
            .clone()
    };
    assert_eq!(delete(&generated), delete(&published));
}

#[test]
fn project_branch_change_is_an_owner_only_mutation_of_one_project() {
    let registry = Registry::new(&actions()).unwrap();
    let command = registry.get("project.branch.change").unwrap();
    assert_eq!(command.kind, Kind::Mutation);
    assert_eq!(command.grant, Some("project.admin"));
    assert!(command.owner_only());
    assert!(command.agent.is_none());
    assert!(available(command, Some(Principal::Owner), None).is_ok());
    assert!(available(command, Some(Principal::Agent), None).is_err());
    let route = command.owner.unwrap();
    assert_eq!(
        (route.method, route.path),
        ("POST", "/api/projects/{id}/branch")
    );
    let schema = params_schema(&route, &BTreeMap::new(), command.name);
    for key in ["project_id", "operation_id", "expected_revision", "branch"] {
        assert!(
            schema["required"].as_array().unwrap().contains(&json!(key)),
            "{key}"
        );
    }
    let project = Uuid::new_v4();
    let params = json!({"project_id": project, "operation_id": Uuid::new_v4(),
        "expected_revision": 3, "branch": "release/v1.4.0"});
    let forwarded = command
        .forward(&route, &request(params.clone()), None)
        .unwrap();
    assert_eq!(forwarded.uri, format!("/api/projects/{project}/branch"));
    let mut body = params;
    body.as_object_mut().unwrap().remove("project_id");
    assert_eq!(forwarded.body, Some(body));
}

#[test]
fn credential_rejection_report_is_an_owner_and_global_supervisor_mutation() {
    let registry = Registry::new(&actions()).unwrap();
    let command = registry
        .get("provider.credential.report_rejection")
        .unwrap();
    assert_eq!(command.kind, Kind::Mutation);
    assert!(available(command, Some(Principal::Owner), None).is_ok());
    assert!(available(command, Some(Principal::Agent), None).is_err());
    let route = command.owner.unwrap();
    assert_eq!(route.path, "/api/provider-credentials/rejected");
    let params =
        json!({"credential": "codex@1", "revision": 3, "provider_message": "refresh_token_reused"});
    let forwarded = command
        .forward(&route, &request(params.clone()), None)
        .unwrap();
    assert_eq!(forwarded.body, Some(params));
}

#[test]
fn pull_request_interventions_reach_owner_and_global_supervisor_with_a_reason() {
    let registry = Registry::new(&actions()).unwrap();
    for (name, path) in [
        ("pull_request.close", "/api/pull-requests/close"),
        ("pull_request.dequeue", "/api/pull-requests/dequeue"),
        ("pull_request.enqueue", "/api/pull-requests/enqueue"),
    ] {
        let command = registry.get(name).unwrap();
        assert_eq!(command.kind, Kind::Mutation);
        assert!(command.owner_only(), "{name} is never granted to an agent");
        assert!(available(command, Some(Principal::Owner), None).is_ok());
        assert!(available(command, Some(Principal::Agent), None).is_err());
        assert!(available(command, Some(Principal::Supervisor), None).is_ok());
        let route = command.owner.unwrap();
        assert_eq!((route.method, route.path), ("POST", path));
        // The path names no project: the owner bridge refuses every project
        // supervisor, so only the global supervisor reaches it.
        assert!(!route.path.contains("projects"));
        if let Some(route) = command.supervisor {
            assert_eq!(route.path, format!("{OWNER_PREFIX}{path}"));
        }
        let schema = params_schema(&route, &BTreeMap::new(), name);
        let mut required = vec!["operation_id", "project_id", "number", "reason"];
        let mut params = json!({"project_id": null, "number": 615});
        if name == "pull_request.enqueue" {
            required.push("expected_head_sha");
            assert_eq!(
                schema["properties"]["expected_head_sha"]["pattern"],
                "^([0-9a-f]{40}|[0-9a-f]{64})$"
            );
            params["expected_head_sha"] = json!("a".repeat(40));
        }
        assert_eq!(schema["required"], json!(required));
        assert_eq!(schema["properties"]["reason"]["minLength"], 1);
        // The outer operation ID and reason travel in the body.
        let (operation, project) = (Uuid::new_v4(), Uuid::new_v4());
        params["project_id"] = json!(project);
        let mut outer = request(params.clone());
        outer.operation_id = Some(operation);
        outer.reason = Some("duplicate of #614".into());
        let forwarded = command.forward(&route, &outer, None).unwrap();
        params["operation_id"] = json!(operation);
        params["reason"] = json!("duplicate of #614");
        assert_eq!(forwarded.body, Some(params));
    }
}

#[test]
fn settings_commands_use_native_routes_and_publish_their_request_schemas() {
    let registry = Registry::new(&actions()).unwrap();
    for (name, method, tail, grant) in [
        ("settings.list", "GET", "list", "dashboard.read"),
        ("settings.get", "GET", "value", "dashboard.read"),
        ("settings.set", "PUT", "value", "settings.admin"),
    ] {
        let spec = registry.get(name).unwrap();
        assert_eq!(spec.grant, Some(grant));
        assert!(spec.agent.is_none());
        for (route, base) in [
            (spec.owner.unwrap(), "/api/v1/settings"),
            (spec.supervisor.unwrap(), "/v1/supervisor/settings"),
        ] {
            assert_eq!(route.path, format!("{base}/{tail}"));
            assert_eq!(route.method, method);
            let schema = params_schema(&route, &BTreeMap::new(), name);
            let props = schema["properties"].as_object().unwrap();
            match name {
                "settings.list" => {
                    for param in ["prefix", "project_id", "depth", "after", "limit"] {
                        assert!(props.contains_key(param), "{param}");
                    }
                }
                "settings.get" => assert_eq!(schema["required"], json!(["key"])),
                "settings.set" => {
                    assert_eq!(
                        schema["required"],
                        json!(["key", "value", "expected_revision", "operation_id"])
                    );
                    assert_eq!(props["reason"]["maxLength"], 1024);
                    assert_eq!(props["expected_revision"]["type"], "string");
                    let mut request = request(
                        json!({"key":"global.roles.developer","value":null,"expected_revision":"1"}),
                    );
                    request.operation_id = Some(Uuid::new_v4());
                    request.reason = Some("Retire this role".into());
                    let forwarded = spec.forward(&route, &request, None).unwrap().body.unwrap();
                    assert_eq!(forwarded["operation_id"], json!(request.operation_id));
                    assert_eq!(forwarded["reason"], "Retire this role");
                    assert!(forwarded["value"].is_null());
                    request
                        .params
                        .insert("operation_id".into(), json!(Uuid::new_v4()));
                    assert!(spec.forward(&route, &request, None).is_err());
                }
                _ => unreachable!(),
            }
        }
    }
    assert!(aq_agent_grants::owner_only("settings.admin"));
    assert!(!aq_agent_grants::grantable("settings.admin"));
}

#[test]
fn published_settings_commands_match_the_registry() {
    let registry = Registry::new(&actions()).unwrap();
    let generated = document(&registry, &BTreeMap::new());
    let published: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json")).unwrap();
    let settings = |document: &Value| -> Vec<Value> {
        document["commands"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|command| command["name"].as_str().unwrap().starts_with("settings."))
            .cloned()
            .collect()
    };
    assert_eq!(settings(&generated), settings(&published));
}

#[test]
fn published_project_admission_capacity_matches_the_registry() {
    let registry = Registry::new(&actions()).unwrap();
    let generated = document(&registry, &BTreeMap::new());
    let published: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json")).unwrap();
    let capacity = |document: &Value| {
        document["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|command| command["name"] == "project.admission.capacity")
            .unwrap()
            .clone()
    };
    assert_eq!(capacity(&generated), capacity(&published));
}

#[test]
fn task_admission_inspection_is_a_read_for_owners_and_supervisors() {
    let registry = Registry::new(&actions()).unwrap();
    let name = "task.admission.inspect";
    let command = registry.get(name).unwrap();
    assert_eq!(command.kind, Kind::Read);
    assert!(command.agent.is_none());
    let owner = command.owner.unwrap();
    let supervisor = command.supervisor.unwrap();
    assert_eq!((owner.method, supervisor.method), ("GET", "GET"));
    assert_eq!(supervisor.path, format!("{OWNER_PREFIX}{}", owner.path));
    let generated = document(&registry, &BTreeMap::new());
    let published: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json")).unwrap();
    let entry = |doc: &Value| {
        doc["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(entry(&generated), entry(&published));
}

#[test]
fn owner_escalation_commands_reach_the_owner_and_the_global_supervisor_bridge() {
    let registry = Registry::new(&actions()).unwrap();
    let escalate = registry.get("supervisor.owner_escalate").unwrap();
    assert_eq!(escalate.kind, Kind::Mutation);
    let route = escalate.owner.unwrap();
    assert_eq!(
        (route.method, route.path),
        ("POST", "/api/owner-escalations")
    );
    assert_eq!(
        escalate.supervisor.unwrap().path,
        format!("{OWNER_PREFIX}/api/owner-escalations")
    );
    assert!(available(escalate, Some(Principal::Agent), None).is_err());
    let params = json!({"project_id": Uuid::new_v4(), "decision_id": Uuid::new_v4(), "revision": 1,
        "decision": "Ship?", "choices": ["yes", "no"], "recommended_choice": "no"});
    let forwarded = escalate
        .forward(&route, &request(params.clone()), None)
        .unwrap();
    assert_eq!(forwarded.body, Some(params));

    let show = registry.get("supervisor.owner_escalation.show").unwrap();
    assert_eq!(show.kind, Kind::Read);
    let decision = Uuid::new_v4();
    let path = "/api/owner-escalations/{decision_id}/revisions/{revision}";
    assert_eq!(show.owner.unwrap().path, path);
    assert_eq!(
        show.supervisor.unwrap().path,
        format!("{OWNER_PREFIX}{path}")
    );
    let forwarded = show
        .forward(
            &show.owner.unwrap(),
            &request(json!({"decision_id": decision, "revision": "2"})),
            None,
        )
        .unwrap();
    assert_eq!(
        forwarded.uri,
        format!("/api/owner-escalations/{decision}/revisions/2")
    );
}

#[cfg(feature = "research_loops")]
#[test]
fn published_project_execution_command_matches_the_registry() {
    const NAME: &str = "project.execution.set";
    let registry = Registry::new(&actions()).unwrap();
    let generated = document(&registry, &BTreeMap::new());
    let command = generated["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|command| command["name"] == NAME)
        .unwrap();
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/commands/v1/commands.json"
    );
    let mut published: Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let entries = published["commands"].as_array_mut().unwrap();
    if std::env::var_os("AQ_REGENERATE_COMMANDS").is_some() {
        entries.retain(|entry| entry["name"] != NAME);
        let at = entries.partition_point(|entry| entry["name"].as_str().unwrap() < NAME);
        entries.insert(at, command.clone());
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&published).unwrap()),
        )
        .unwrap();
    } else {
        assert_eq!(
            entries.iter().find(|entry| entry["name"] == NAME),
            Some(command)
        );
    }
}

/// Epic research-loops: `research.loop.start {project_id, source_id,
/// direction}` is an owner write on the project's own route, so a supervisor
/// reaches it through the owner bridge, which admits a project supervisor
/// for that project only. Its published entry is the registry's
/// (`AQ_REGENERATE_COMMANDS=1` writes it).
#[cfg(feature = "research_loops")]
#[test]
fn research_loop_start_is_an_owner_write_on_the_project_route() {
    const NAME: &str = "research.loop.start";
    let registry = Registry::new(&actions()).unwrap();
    let spec = registry.get(NAME).unwrap();
    assert_eq!(
        (spec.kind, spec.grant),
        (Kind::Mutation, Some("project.admin"))
    );
    assert!(spec.agent.is_none());
    let owner = spec.owner.unwrap();
    assert_eq!(
        (owner.method, owner.path),
        ("POST", "/api/projects/{project}/research/loops")
    );
    assert_eq!(
        spec.supervisor.unwrap().path,
        format!("{OWNER_PREFIX}{}", owner.path)
    );
    let schema = params_schema(&owner, &BTreeMap::new(), NAME);
    assert_eq!(
        schema["required"],
        json!(["project_id", "source_id", "direction"])
    );
    assert_eq!(
        schema["properties"]["direction"]["enum"],
        json!(["higher_is_better", "lower_is_better"])
    );
    let project = Uuid::from_u128(1);
    let request = CommandRequest {
        params:
            json!({"project_id": project, "source_id": "research", "direction": "lower_is_better"})
                .as_object()
                .unwrap()
                .clone(),
        ..Default::default()
    };
    let forwarded = spec.forward(&owner, &request, None).unwrap();
    assert_eq!(
        (forwarded.method, forwarded.uri),
        ("POST", format!("/api/projects/{project}/research/loops"))
    );
    assert_eq!(
        forwarded.body.unwrap(),
        json!({"source_id": "research", "direction": "lower_is_better"})
    );
    let generated = document(&registry, &BTreeMap::new());
    let command = generated["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|command| command["name"] == NAME)
        .unwrap();
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/commands/v1/commands.json"
    );
    let mut published: Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let entries = published["commands"].as_array_mut().unwrap();
    if std::env::var_os("AQ_REGENERATE_COMMANDS").is_some() {
        entries.retain(|entry| entry["name"] != NAME);
        let at = entries.partition_point(|entry| entry["name"].as_str().unwrap() < NAME);
        entries.insert(at, command.clone());
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&published).unwrap()),
        )
        .unwrap();
    } else {
        assert_eq!(
            entries.iter().find(|entry| entry["name"] == NAME),
            Some(command)
        );
    }
}

/// Increment 2 of the settings commands: every legacy `settings.<group>.*`
/// entry names the `settings.*` command and key that replace it. That the
/// key resolves is checked against the role store's settings catalog
/// (aq-role-settings `legacy_settings_commands_name_keys_the_catalog_resolves`).
#[test]
fn restore_publishes_the_saved_family_and_predecessor_fences() {
    let registry = Registry::new(&actions()).unwrap();
    let name = "playbook.source.restore";
    let spec = registry.get(name).unwrap();
    assert!(spec.agent.is_none());
    assert_eq!(spec.grant, Some("playbook.author"));
    let owner = spec.owner.unwrap();
    let schema = params_schema(&owner, &BTreeMap::new(), name);
    let published: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json")).unwrap();
    let command = published["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap();
    assert_eq!(command["principals"]["owner"]["params_schema"], schema);
    assert_eq!(
        schema["required"],
        json!(["source_id", "run", "expected_artifact"])
    );
    let body = json!({"run": 17, "expected_artifact": "preceding"});
    let mut params = body.clone();
    params["source_id"] = json!("delivery");
    let forwarded = spec.forward(&owner, &request(params), None).unwrap();
    assert_eq!(
        (forwarded.method, forwarded.uri.as_str()),
        ("POST", "/api/playbooks/sources/delivery/restore")
    );
    assert_eq!(forwarded.body, Some(body));
}

#[test]
fn playbook_source_register_and_edit_publish_optional_callees_and_forward_them() {
    let registry = Registry::new(&actions()).unwrap();
    for (name, params, method, uri) in [
        (
            "playbook.source.register",
            json!({
                "id": "caller", "binding": "aq.caller", "purpose": "Call a child",
                "markdown": "Call the child and return.", "commands": ["work.read"],
                "events": [], "callees": ["aq.callee"]
            }),
            "POST",
            "/api/playbooks/sources",
        ),
        (
            "playbook.source.edit",
            json!({
                "source_id": "caller", "markdown": "Call the child and return.",
                "expected_revision": 1, "callees": []
            }),
            "PUT",
            "/api/playbooks/sources/caller/markdown",
        ),
    ] {
        let command = registry.get(name).unwrap();
        let route = command.owner.unwrap();
        let schema = params_schema(&route, &BTreeMap::new(), name);
        let published: Value =
            serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json"))
                .unwrap();
        let published = published["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap();
        assert_eq!(published["principals"]["owner"]["params_schema"], schema);
        assert_eq!(
            published["principals"]["owner"]["params_digest"],
            digest(&schema)
        );
        assert_eq!(schema["properties"]["callees"]["type"], "array");
        assert_eq!(schema["properties"]["callees"]["items"]["type"], "string");
        assert!(
            !schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("callees"))
        );
        let forwarded = command
            .forward(&route, &request(params.clone()), None)
            .unwrap();
        assert_eq!((forwarded.method, forwarded.uri.as_str()), (method, uri));
        assert_eq!(forwarded.body.unwrap()["callees"], params["callees"]);
    }
}

#[test]
fn workspace_withdraw_routes_identify_one_request_and_preserve_task_scope() {
    let registry = Registry::new(&actions()).unwrap();
    let command = registry.get("task.workspace.withdraw").unwrap();
    assert_eq!(command.target, TargetRule::AttemptTask);
    assert_eq!(command.grant, Some(aq_agent_grants::op::WORKSPACE_REQUEST));
    for (principal, params, path) in [
        (
            Principal::Owner,
            json!({"home_project_id":"home","task_id":"task","service":"postgres"}),
            "/api/projects/home/tasks/task/workspace/withdraw",
        ),
        (
            Principal::Agent,
            json!({"service":"postgres"}),
            "/v1/agent/workspace/withdraw",
        ),
    ] {
        let forwarded = command
            .forward(command.route(principal).unwrap(), &request(params), None)
            .unwrap();
        assert_eq!(forwarded.method, "POST");
        assert_eq!(forwarded.uri, path);
        assert_eq!(forwarded.body, Some(json!({"service":"postgres"})));
    }
    let route = command.supervisor.unwrap();
    let forwarded = command
        .forward(
            &route,
            &request(
                json!({"home_project_id":"home","task_id":"task","target_project_id":"source"}),
            ),
            None,
        )
        .unwrap();
    assert_eq!(
        forwarded.uri,
        format!("{OWNER_PREFIX}/api/projects/home/tasks/task/workspace/withdraw")
    );
    assert_eq!(forwarded.body, Some(json!({"target_project_id":"source"})));
}

#[test]
fn published_workspace_request_and_withdraw_match_registry() {
    let registry = Registry::new(&actions()).unwrap();
    let generated = document(&registry, &BTreeMap::new());
    let published: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json")).unwrap();
    for name in ["task.workspace.request", "task.workspace.withdraw"] {
        let entry = |doc: &Value| {
            doc["commands"]
                .as_array()
                .unwrap()
                .iter()
                .find(|command| command["name"] == name)
                .unwrap()
                .clone()
        };
        assert_eq!(entry(&generated), entry(&published), "{name}");
    }
}

#[test]
fn owner_test_commands_publish_schemas_and_forward_scoped_routes() {
    let registry = Registry::new(&actions()).unwrap();
    let test = Uuid::from_u128(42).to_string();
    let published: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json")).unwrap();
    for (action, method) in [
        ("add", "POST"),
        ("list", "GET"),
        ("show", "GET"),
        ("remove", "DELETE"),
    ] {
        let name = format!("playbook.source.test.{action}");
        let spec = registry.get(&name).unwrap();
        assert!(spec.agent.is_none());
        let route = spec.owner.unwrap();
        let schema = params_schema(&route, &BTreeMap::new(), &name);
        assert!(schema["properties"]["source_id"].is_object());
        let entry = published["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap();
        assert_eq!(entry["principals"]["owner"]["params_schema"], schema);
        let mut params = json!({"source_id":"routing"});
        if matches!(action, "show" | "remove") {
            params["test_id"] = json!(test);
        }
        if action == "add" {
            params["name"] = json!("A requirement");
            params["situation"] = json!("Handle the situation");
            assert!(schema["properties"]["case"].is_object());
        }
        let forwarded = spec.forward(&route, &request(params), None).unwrap();
        assert_eq!(forwarded.method, method);
        let expected = if matches!(action, "show" | "remove") {
            format!("/api/playbooks/sources/routing/tests/{test}")
        } else {
            "/api/playbooks/sources/routing/tests".into()
        };
        assert_eq!(forwarded.uri, expected);
    }
}

#[test]
fn supervisor_telemetry_is_discoverable_and_forwards_its_window() {
    let registry = Registry::new(&actions()).unwrap();
    let name = "session.supervisor.telemetry";
    let spec = registry.get(name).unwrap();
    assert!(spec.agent.is_none());
    assert!(
        spec.summary
            .contains("nullable cause_at_ms in Unix epoch milliseconds")
    );
    assert!(spec.summary.contains("missing timestamps are not inferred"));
    assert!(spec.summary.contains("No message bodies"));
    let conversation = uuid::Uuid::new_v4();
    let request = serde_json::from_value(json!({"params":{
        "conversation_id":conversation,"after_sequence":1,"through_sequence":3,
        "from_ms":10,"until_ms":20,"limit":2
    }}))
    .unwrap();
    for principal in [Principal::Owner, Principal::Supervisor] {
        let discovery = registry.discovery(Some(principal), None, false);
        assert!(
            discovery["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == name)
        );
        let route = spec.route(principal).unwrap();
        let schema = params_schema(route, &Default::default(), name);
        assert_eq!(schema["required"], json!(["conversation_id"]));
        let forward = spec.forward(route, &request, None).unwrap();
        assert_eq!(forward.method, "GET");
        assert!(forward.uri.contains(&format!("/{conversation}/telemetry?")));
        for param in [
            "after_sequence=1",
            "through_sequence=3",
            "from_ms=10",
            "until_ms=20",
            "limit=2",
        ] {
            assert!(forward.uri.contains(param), "{}", forward.uri);
        }
    }

    let published: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json")).unwrap();
    let generated = document(&registry, &Default::default());
    let command = |catalog: &Value| {
        catalog["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(command(&generated), command(&published));
}

#[cfg(feature = "provider_records")]
#[test]
fn login_import_is_strictly_owner_only() {
    let registry = Registry::new(&actions()).unwrap();
    let command = registry.get("provider.login.import").unwrap();
    assert!(command.owner_only());
    assert!(command.owner.is_some());
    assert!(command.agent.is_none());
    assert!(command.supervisor.is_none());
}

#[test]
fn parser_authorization_commands_are_owner_and_global_supervisor_only() {
    let registry = Registry::new(&actions()).unwrap();
    let generated = document(&registry, &BTreeMap::new());
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/commands/v1/commands.json"
    );
    let mut published: Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    for suffix in [
        "check",
        "release",
        "upload",
        "authorize",
        "rollback",
        "verify_fresh",
    ] {
        let name = format!("observation.parser.{suffix}");
        let command = registry.get(&name).unwrap();
        assert!(command.agent.is_none());
        assert_eq!(command.grant, Some("intelligence.admin"));
        let owner = command.owner.unwrap();
        assert_eq!(
            command.supervisor.unwrap().path,
            format!("{OWNER_PREFIX}{}", owner.path)
        );
        let entry = generated["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap();
        if std::env::var_os("AQ_REGENERATE_COMMANDS").is_some() {
            let list = published["commands"].as_array_mut().unwrap();
            list.retain(|c| c["name"] != name);
            list.push(entry.clone());
        } else {
            assert!(published["commands"].as_array().unwrap().contains(entry));
        }
    }
    if std::env::var_os("AQ_REGENERATE_COMMANDS").is_some() {
        published["commands"]
            .as_array_mut()
            .unwrap()
            .sort_by_key(|c| c["name"].as_str().unwrap().to_owned());
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&published).unwrap()),
        )
        .unwrap();
    }
}

#[cfg(feature = "scoped_playbooks")]
#[test]
fn scoped_playbook_commands_discover_and_forward_task_params() {
    let r = Registry::new(&actions()).unwrap();
    let grants = aq_agent_grants::resolve::default_coding();
    let commands = r.agent_commands(&grants);
    for name in [
        "playbook.run.start",
        "playbook.run.show",
        "playbook.run.wait",
    ] {
        assert!(commands.iter().any(|c| c == name), "{name}");
        assert!(
            !r.agent_commands(&aq_agent_grants::GrantSet::new(vec![]).unwrap())
                .contains(&name.to_owned())
        );
    }
    let start = r.get("playbook.run.start").unwrap();
    let mut req = request(json!({"playbook_id":"review"}));
    req.operation_id = Some(Uuid::new_v4());
    let body = start
        .forward(start.agent.as_ref().unwrap(), &req, None)
        .unwrap()
        .body
        .unwrap();
    assert_eq!(body["playbook_id"], "review");
    assert_eq!(body["operation_id"], json!(req.operation_id));
    assert!(body.get("project_id").is_none());
}

#[test]
fn library_commands_require_the_scoped_feature() {
    let registry = Registry::new(&actions()).unwrap();
    let count = registry
        .commands()
        .iter()
        .filter(|c| c.name.starts_with("playbook.library."))
        .count();
    assert_eq!(
        count,
        if cfg!(feature = "scoped_playbooks") {
            12
        } else {
            0
        }
    );
    for legacy in registry
        .commands()
        .iter()
        .filter(|c| c.name.starts_with("playbook.source.") && c.kind == Kind::Mutation)
    {
        assert!(legacy.owner.is_some());
        assert_eq!(
            legacy.supervisor.is_some(),
            !cfg!(feature = "scoped_playbooks"),
            "{}",
            legacy.name
        );
    }
}

#[cfg(feature = "scoped_playbooks")]
#[test]
fn scoped_library_forwards_the_same_typed_requests_through_both_bridges() {
    let registry = Registry::new(&actions()).unwrap();
    let bridge = OWNER_PREFIX;
    let prefix = "/api/playbooks/library";
    let project = "00000000-0000-4000-8000-000000000010";
    let create =
        json!({"name":"checks","purpose":"review","scope":{"kind":"project","project_id":project}});
    let id = json!({"id":"checks"});
    let compile = json!({"id":"checks","cid":"17"});
    for (name, method, params, suffix, body) in [
        (
            "list",
            "GET",
            json!({"project_id":project}),
            "?project_id=00000000-0000-4000-8000-000000000010",
            None,
        ),
        ("show", "GET", id.clone(), "/checks", None),
        (
            "description",
            "GET",
            id.clone(),
            "/checks/description",
            None,
        ),
        ("compiles", "GET", id.clone(), "/checks/compiles", None),
        (
            "compile_description",
            "GET",
            compile.clone(),
            "/checks/compiles/17/description",
            None,
        ),
        (
            "graph",
            "GET",
            json!({"id":"checks","compile":"17"}),
            "/checks/graph?compile=17",
            None,
        ),
        ("create", "POST", create.clone(), "", Some(create)),
        (
            "edit",
            "PUT",
            json!({"id":"checks","markdown":"test","expected_revision":1}),
            "/checks/description",
            Some(json!({"markdown":"test","expected_revision":1})),
        ),
        (
            "compile",
            "POST",
            json!({"id":"checks","expected_revision":2}),
            "/checks/compiles",
            Some(json!({"expected_revision":2})),
        ),
        (
            "answer",
            "POST",
            json!({"id":"checks","cid":"17","answer":"keep"}),
            "/checks/compiles/17/answer",
            Some(json!({"answer":"keep"})),
        ),
        (
            "restore",
            "POST",
            compile,
            "/checks/compiles/17/restore",
            Some(json!({})),
        ),
        (
            "delete",
            "DELETE",
            json!({"id":"checks","expected_revision":3}),
            "/checks?expected_revision=3",
            None,
        ),
    ] {
        let name = format!("playbook.library.{name}");
        let command = registry.get(&name).unwrap();
        assert!(command.owner_only() && command.agent.is_none(), "{name}");
        let requested = request(params);
        for (route, base) in [
            (command.owner.unwrap(), ""),
            (command.supervisor.unwrap(), bridge),
        ] {
            let result = command.forward(&route, &requested, None).unwrap();
            assert_eq!(result.method, method, "{name}");
            assert_eq!(result.uri, format!("{base}{prefix}{suffix}"), "{name}");
            assert_eq!(result.body, body, "{name}");
            let schema = params_schema(&route, &BTreeMap::new(), &name);
            assert_eq!(schema["additionalProperties"], false, "{name}");
            for key in requested.params.keys() {
                assert!(schema["properties"].get(key).is_some(), "{name} {key}");
            }
        }
    }
    let show = registry.get("playbook.library.show").unwrap();
    for bad in [
        json!({"id":"../other"}),
        json!({"id":"checks","expected_revision":3}),
    ] {
        assert!(
            show.forward(&show.supervisor.unwrap(), &request(bad), None)
                .is_err()
        );
    }
}

#[test]
fn workspace_request_operation_ids_are_command_metadata() {
    let registry = Registry::new(&actions()).unwrap();
    let command = registry.get("task.workspace.request").unwrap();
    let route = command.agent.as_ref().unwrap();
    let op = Uuid::new_v4();
    for body in [
        json!({"target_project_id":Uuid::new_v4(),"access":"read"}),
        json!({"service":"postgres"}),
        json!({"workspace":[{"service":"postgres"}]}),
    ] {
        for outer in [None, Some(op)] {
            for inner in [false, true] {
                let mut params = body.as_object().unwrap().clone();
                if inner {
                    params.insert("operation_id".into(), json!(op));
                }
                let request = CommandRequest {
                    operation_id: outer,
                    params,
                    ..Default::default()
                };
                assert_eq!(
                    command.forward(route, &request, None).unwrap().body,
                    Some(body.clone())
                );
            }
        }
    }
    let request = CommandRequest {
        operation_id: Some(op),
        params: json!({"service":"postgres","operation_id":Uuid::new_v4()})
            .as_object()
            .unwrap()
            .clone(),
        ..Default::default()
    };
    assert!(
        command
            .forward(route, &request, None)
            .unwrap_err()
            .0
            .contains("operation_id")
    );
}

#[test]
fn binding_reapproval_publishes_owner_and_supervisor_routes_only() {
    let registry = Registry::new(&actions()).unwrap();
    let command = registry.get("workspace.binding.reapprove").unwrap();
    assert!(command.agent.is_none());
    assert_eq!(
        command.owner.unwrap().path,
        "/api/workspace-bindings/reapprove"
    );
    assert_eq!(
        command.supervisor.unwrap().path,
        "/v1/supervisor/owner/api/workspace-bindings/reapprove"
    );
    let generated = document(&registry, &BTreeMap::new());
    let expected = generated["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == command.name)
        .unwrap();
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/commands/v1/commands.json"
    );
    let mut published: Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    if std::env::var_os("AQ_REGENERATE_COMMANDS").is_some() {
        let entries = published["commands"].as_array_mut().unwrap();
        entries.retain(|c| c["name"] != command.name);
        entries.push(expected.clone());
        entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&published).unwrap()),
        )
        .unwrap();
    }
    assert!(published["commands"].as_array().unwrap().contains(expected));
}

#[test]
fn published_delivery_withdrawal_matches_registry() {
    let registry = Registry::new(&actions()).unwrap();
    let generated = document(&registry, &BTreeMap::new());
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/commands/v1/commands.json"
    );
    let mut published: Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let expected = generated["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "task.delivery.withdraw")
        .unwrap();
    if std::env::var_os("AQ_REGENERATE_COMMANDS").is_some() {
        let entries = published["commands"].as_array_mut().unwrap();
        entries.retain(|c| c["name"] != "task.delivery.withdraw");
        entries.push(expected.clone());
        entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&published).unwrap()),
        )
        .unwrap();
    }
    let actual = published["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "task.delivery.withdraw")
        .unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn workspace_approval_choice_is_published_on_supervisor_questions() {
    let registry = Registry::new(&actions()).unwrap();
    let command = registry.get("question.ask").unwrap();
    let schema = params_schema(&command.owner.unwrap(), &BTreeMap::new(), command.name);
    let approval = &schema["properties"]["workspace_approval"];
    assert_eq!(
        approval["properties"]["scope"]["properties"]["access"]["enum"],
        json!(["read"])
    );
    assert_eq!(
        approval["properties"]["scope"]["required"],
        json!([
            "home_project_id",
            "task_id",
            "workspace_id",
            "target_project_id",
            "target_project_revision",
            "access"
        ])
    );
    let scope = json!({"option_id":"c1","scope":{
        "home_project_id":Uuid::from_u128(1),"task_id":Uuid::from_u128(2),
        "workspace_id":Uuid::from_u128(3),"target_project_id":Uuid::from_u128(4),
        "target_project_revision":2,"access":"read"}});
    let params = json!({"project_id":Uuid::from_u128(1),"task_id":Uuid::from_u128(2),
        "operation_id":Uuid::from_u128(5),"question":"Re-pin read access?",
        "choices":["Approve","Deny"],"recommended_choice":"Approve",
        "workspace_approval":scope});
    let forwarded = command
        .forward(&command.supervisor.unwrap(), &request(params), None)
        .unwrap();
    assert_eq!(forwarded.body.unwrap()["workspace_approval"], scope);
    // Worker-created questions cannot declare this supervisor authorization.
    let worker = params_schema(&command.agent.unwrap(), &BTreeMap::new(), command.name);
    assert!(worker["properties"].get("workspace_approval").is_none());
    let generated = document(&registry, &BTreeMap::new());
    let expected = generated["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == command.name)
        .unwrap();
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/commands/v1/commands.json"
    );
    let mut published: Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    if std::env::var_os("AQ_REGENERATE_COMMANDS").is_some() {
        let entries = published["commands"].as_array_mut().unwrap();
        entries.retain(|entry| entry["name"] != command.name);
        entries.push(expected.clone());
        entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&published).unwrap()),
        )
        .unwrap();
    }
    assert!(published["commands"].as_array().unwrap().contains(expected));
}

#[test]
fn home_ref_commands_forward_exact_branch_mutations_and_reads() {
    let registry = Registry::new(&actions()).unwrap();
    let project = Uuid::new_v4();
    for action in ["add", "remove"] {
        let name = format!("project.binding.refs.{action}");
        let command = registry.get(&name).unwrap();
        assert_eq!(command.kind, Kind::Mutation);
        assert!(available(command, Some(Principal::Owner), None).is_ok());
        assert!(available(command, Some(Principal::Agent), None).is_err());
        let route = command.owner.unwrap();
        let forwarded = command
            .forward(
                &route,
                &request(json!({"project_id":project,
            "operation_id":Uuid::new_v4(),"expected_revision":1,"branch":"release/foo"})),
                None,
            )
            .unwrap();
        assert_eq!(
            forwarded.uri,
            format!("/api/projects/{project}/binding/refs/{action}")
        );
        assert_eq!(forwarded.body.unwrap()["branch"], "release/foo");
    }
    let read = registry.get("project.binding.refs.show").unwrap();
    assert_eq!(read.kind, Kind::Read);
    assert_eq!(read.owner.unwrap().path, "/api/projects/{id}/binding/refs");
    let generated = document(&registry, &BTreeMap::new());
    let published: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/commands.json")).unwrap();
    let entry = |doc: &Value, name: &str| {
        doc["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap()
            .clone()
    };
    for name in [
        "project.binding.refs.add",
        "project.binding.refs.remove",
        "project.binding.refs.show",
    ] {
        assert_eq!(entry(&generated, name), entry(&published, name), "{name}");
    }
}
