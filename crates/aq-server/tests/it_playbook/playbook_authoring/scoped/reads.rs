use super::*;
use authoring::{
    library::GraphCache,
    model::{Artifact, CallMode, CallableDependency, DependencySelection, Expr, Operation, Step},
};

fn artifact() -> Artifact {
    let workspace = authoring::compiler::draft::Workspace {
        markdown: example("source.md").into(),
        record: serde_json::from_str(example("record.json")).unwrap(),
        catalog: authoring::compiler::docs::catalog_registry(),
        facts: serde_json::from_str(example("facts.json")).unwrap(),
        draft: serde_json::from_str(example("draft.json")).unwrap(),
    };
    authoring::compiler::draft::seal(&workspace).unwrap()
}

fn caller(mut a: Artifact, target: &Artifact, step: &str) -> Artifact {
    a.content.dependencies.insert(
        target.content.playbook.id.clone(),
        CallableDependency {
            binding: target.content.playbook.id.clone(),
            selection: DependencySelection::Exact,
            artifact: target.digest.clone(),
            interfaces: target.content.playbook.entries.clone(),
            capabilities: BTreeSet::new(),
            scope: target.content.playbook.scope.clone(),
            dependencies: BTreeSet::new(),
        },
    );
    a.content.playbook.steps.insert(
        step.into(),
        Step {
            op: Operation::Call {
                dependency: target.content.playbook.id.clone(),
                entry: target
                    .content
                    .playbook
                    .entries
                    .keys()
                    .next()
                    .unwrap()
                    .clone(),
                input: Expr::literal(json!({})),
                mode: CallMode::Wait,
                bind: "called".into(),
            },
            edges: BTreeMap::new(),
            on_error: None,
        },
    );
    // This fixture models persisted read data, without running the new call.
    a.digest = authoring::source_digest(&serde_json::to_string(&a.content).unwrap());
    a
}

async fn persist(host: &Host, id: &str, a: &Artifact, parent_run: Option<i64>) -> i64 {
    sqlx::query("INSERT INTO playbook_sources(id,name,kind,binding,scope,purpose,judgment_purpose,commands,events,capabilities,facts,markdown,revision,updated_at_ms) VALUES($1,$1,'registered',$2,'project','Read fixture','playbook_call','[]','[]','[]','[]','Description Markdown sentinel',1,1)")
        .bind(id).bind(&a.content.playbook.id).execute(&host.pool).await.unwrap();
    save_artifact(host, id, a, parent_run).await
}

async fn save_artifact(host: &Host, id: &str, a: &Artifact, parent_run: Option<i64>) -> i64 {
    sqlx::query_scalar("INSERT INTO playbook_authoring_runs(source_id,source_revision,source_digest,facts_digest,record_digest,status,active,artifact_digest,artifact,created_at_ms,finished_at_ms,parent_run_id) VALUES($1,1,$2,$2,$2,'saved',true,$3,$4,1,2,$5) RETURNING id")
        .bind(id).bind(authoring::source_digest("Description Markdown sentinel"))
        .bind(&a.digest).bind(serde_json::to_value(a).unwrap()).bind(parent_run)
        .fetch_one(&host.pool).await.unwrap()
}

fn cached_api(host: &Host, cache: &GraphCache) -> Api {
    Api(
        authoring::library::routes_with_graph_cache::<Host, Owner, Refused>(cache.clone())
            .with_state(host.clone()),
    )
}

async fn contract(api: &Api, id: &str, a: &Artifact, called_by: Value) {
    let (status, value) = api.call("GET", &format!("{LIBRARY}/{id}"), None).await;
    assert_eq!(status, 200, "{value}");
    let p = &a.content.playbook;
    assert_eq!(value["calls"], json!(["message.send", "work.read"]));
    assert_eq!(value["reacts_to"], json!(["aq.work.changed"]));
    assert_eq!(value["entries"].as_object().unwrap().len(), p.entries.len());
    for (name, entry) in &p.entries {
        assert_eq!(value["entries"][name]["manual"], true);
        assert_eq!(value["entries"][name]["takes"], json!(entry.input));
        assert_eq!(value["entries"][name]["ends_with"], json!(entry.outcomes));
    }
    assert_eq!(value["called_by"], called_by);
    assert_eq!(value["active_artifact"], a.digest);
}

#[tokio::test]
async fn parent_and_child_reads_follow_active_artifacts_after_reopening_routes() {
    let (_db, host, _) = api().await;
    let mut child = artifact();
    child.content.playbook.id = "read-child".into();
    let entry = child
        .content
        .playbook
        .entries
        .values()
        .next()
        .unwrap()
        .clone();
    child
        .content
        .playbook
        .entries
        .insert("child-only".into(), entry);
    child.digest = authoring::source_digest("read-child artifact");
    let mut parent = caller(artifact(), &child, "call-child");
    parent.content.playbook.id = "read-parent".into();
    parent.digest = authoring::source_digest("read-parent artifact");
    let parent_run = persist(&host, "parent", &parent, None).await;
    persist(&host, "child", &child, Some(parent_run)).await;
    sqlx::query("UPDATE playbook_sources SET parent_source_id='parent',child_name='child',markdown=NULL WHERE id='child'")
        .execute(&host.pool).await.unwrap();
    let mut external = caller(artifact(), &parent, "call-parent");
    external.content.playbook.id = "external".into();
    external = caller(external, &child, "also-call-child");
    persist(&host, "external", &external, None).await;
    for _ in 0..2 {
        // A fresh router and cache model process restart: all reads use storage.
        let api = cached_api(&host, &GraphCache::default());
        contract(
            &api,
            "parent",
            &parent,
            json!([{"playbook_id":"external","playbook_name":"external","step_id":"call-parent"}]),
        )
        .await;
        contract(
            &api,
            "child",
            &child,
            json!([
                {"playbook_id":"external","playbook_name":"external","step_id":"also-call-child"},
                {"playbook_id":"parent","playbook_name":"parent","step_id":"call-child"}
            ]),
        )
        .await;
        for id in ["parent", "child"] {
            let (status, graph) = api
                .call("GET", &format!("{LIBRARY}/{id}/graph"), None)
                .await;
            assert_eq!(status, 200, "{graph}");
            assert!(!graph.to_string().contains("Description Markdown sentinel"));
            assert!(graph.get("markdown").is_none());
            assert!(graph.get("description").is_none());
        }
    }
}

#[tokio::test]
async fn graphs_are_built_once_per_digest_and_evicted_after_artifact_retention() {
    let (_db, host, _) = api().await;
    let original = artifact();
    let run = persist(&host, "cached", &original, None).await;
    let cache = GraphCache::default();
    let api = cached_api(&host, &cache);
    let path = format!("{LIBRARY}/cached/graph");
    let (a, b) = tokio::join!(api.call("GET", &path, None), api.call("GET", &path, None));
    assert_eq!(a.0, 200);
    assert_eq!(a, b);
    assert_eq!(cache.builds(), 1);
    assert_graph(&a.1, &original);
    let mut revised = original.clone();
    revised.content.playbook.entries.clear();
    revised.digest = authoring::source_digest("revised artifact");
    sqlx::query("UPDATE playbook_authoring_runs SET active=false WHERE id=$1")
        .bind(run)
        .execute(&host.pool)
        .await
        .unwrap();
    let revised_run = save_artifact(&host, "cached", &revised, None).await;
    assert_eq!(api.call("GET", &path, None).await.1["entries"], json!({}));
    assert_eq!(cache.builds(), 2);
    // Retained historical compiles reuse the same digest projection.
    assert_eq!(
        api.call("GET", &format!("{path}?compile={run}"), None)
            .await,
        a
    );
    assert_eq!(cache.builds(), 2);
    sqlx::query("DELETE FROM playbook_authoring_runs WHERE id=$1")
        .bind(run)
        .execute(&host.pool)
        .await
        .unwrap();
    assert_eq!(api.call("GET", &path, None).await.0, 200);
    // Reintroducing a dropped digest proves its old cache entry was evicted.
    sqlx::query("UPDATE playbook_authoring_runs SET active=false WHERE id=$1")
        .bind(revised_run)
        .execute(&host.pool)
        .await
        .unwrap();
    save_artifact(&host, "cached", &original, None).await;
    assert_eq!(api.call("GET", &path, None).await, a);
    assert_eq!(cache.builds(), 3);
}

fn assert_graph(graph: &Value, artifact: &Artifact) {
    assert_eq!(graph["artifact"], artifact.digest);
    assert_eq!(graph["entries"], json!(artifact.content.playbook.entries));
    assert!(graph["values"].is_array() && graph["chains"].is_array());
    assert!(graph.get("description").is_none() && graph.get("markdown").is_none());
    let steps = graph["steps"].as_array().unwrap();
    assert_eq!(steps.len(), artifact.content.playbook.steps.len());
    for step in steps {
        let raw = &artifact.content.playbook.steps[step["id"].as_str().unwrap()];
        assert_eq!(step["raw"], json!(raw));
        assert_eq!(step["kind"], step["raw"]["op"]["kind"]);
        assert!(step.get("facts").is_none() && step.get("phrases").is_none());
        assert!(step["exits"].is_array() && step["detail"].is_object());
        let reference = &step["reference"];
        let opening = reference["summary_markdown"].as_str().unwrap();
        assert!(!opening.is_empty());
        assert!(authoring::model::explain::step_reference(&raw.op).starts_with(opening));
        assert!(reference["url"].as_str().unwrap().ends_with(&format!(
            "/docs/steps/{}.md",
            step["kind"].as_str().unwrap()
        )));
        if let Operation::Invoke { command, .. } = &raw.op {
            assert_eq!(step["detail"]["command"], command.name);
        }
    }
}

#[tokio::test]
async fn inspector_shows_matching_source_lines_project_literals_and_library_links() {
    let (_db, host, api) = api().await;
    let project = Uuid::new_v4();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')")
        .bind(project).bind(json!({"name":"Inspector project"})).execute(&host.pool).await.unwrap();
    let mut child = artifact();
    child.content.playbook.id = "aq.delivery.hold".into();
    child.digest = authoring::source_digest("Inspector child");
    let mut parent = caller(artifact(), &child, "launch");
    parent.content.playbook.id = "aq.delivery".into();
    parent.content.playbook.steps.insert(
        "project-check".into(),
        Step {
            op: Operation::Decide {
                predicate: Expr::literal(json!(project)),
            },
            edges: BTreeMap::new(),
            on_error: None,
        },
    );
    parent.content.source_map.insert(
        "steps.project-check".into(),
        authoring::model::SourceLocation { line: 4, column: 1 },
    );
    parent.digest = authoring::source_digest("Inspector parent");
    let run = persist(&host, "delivery", &parent, None).await;
    sqlx::query("UPDATE playbook_authoring_runs SET markdown=$1 WHERE id=$2")
        .bind(example("source.md"))
        .bind(run)
        .execute(&host.pool)
        .await
        .unwrap();
    persist(&host, "delivery-hold", &child, Some(run)).await;
    let result = api
        .call("GET", "/api/playbooks/library/delivery/graph", None)
        .await;
    assert_eq!(result.0, 200, "{}", result.1);
    assert_graph(&result.1, &parent);
    let steps = result.1["steps"].as_array().unwrap();
    let check = steps.iter().find(|s| s["id"] == "project-check").unwrap();
    assert_eq!(check["source"]["line"], 1);
    assert_eq!(
        check["source"]["text"],
        example("source.md").lines().next().unwrap()
    );
    assert_eq!(
        check["detail"]["condition"]["names"],
        json!([{"id":project,"name":"Inspector project"}])
    );
    // A supervisor cache hit must not inherit the owner's project directory.
    let supervisor = super::super::scoped_supervision::delegated(&api, None);
    let (status, graph) = supervisor
        .call("GET", "/api/playbooks/library/delivery/graph", None)
        .await;
    assert_eq!(status, 200, "{graph}");
    let check = graph["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "project-check")
        .unwrap();
    assert_eq!(check["detail"]["condition"]["names"], json!([]));
    let launch = steps.iter().find(|s| s["id"] == "launch").unwrap();
    assert_eq!(launch["detail"]["playbook_id"], "delivery-hold");
    assert_eq!(launch["detail"]["playbook_name"], "delivery-hold");
    assert_eq!(
        api.call("GET", "/api/playbooks/delivery/graph", None).await,
        result
    );
    for path in ["/api/playbooks/", "/api/playbooks/library/", LIBRARY] {
        assert_eq!(api.call("GET", path, None).await.0, 200, "{path}");
    }
}

#[tokio::test]
async fn inspector_roundtrips_every_shipped_delivery_step_and_child_link() {
    let (_db, host, api) = api().await;
    let family: Vec<Value> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../aq-playbook-authoring/defaults/delivery/family.json"
    )))
    .unwrap();
    let mut books = BTreeMap::new();
    for item in family {
        let artifact: Artifact = serde_json::from_value(item["artifact"].clone()).unwrap();
        let name = item["name"].as_str().unwrap().to_owned();
        books.insert(name, artifact);
    }
    let parent = books.remove("parent").unwrap();
    let parent_run = persist(&host, "delivery", &parent, None).await;
    assert_eq!(books.len(), 6);
    for (name, child) in &books {
        let id = format!("delivery-{name}");
        persist(&host, &id, child, Some(parent_run)).await;
        let (status, graph) = api
            .call("GET", &format!("{LIBRARY}/{id}/graph"), None)
            .await;
        assert_eq!(status, 200, "{graph}");
        assert_graph(&graph, child);
    }
    let (status, graph) = api
        .call("GET", &format!("{LIBRARY}/delivery/graph"), None)
        .await;
    assert_eq!(status, 200, "{graph}");
    assert_graph(&graph, &parent);
    let mut seen = BTreeSet::new();
    for step in graph["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["kind"] == "call")
    {
        let detail = &step["detail"];
        let dependency = step["raw"]["op"]["dependency"].as_str().unwrap();
        assert_eq!(detail["playbook_id"], format!("delivery-{dependency}"));
        let entry = &books[dependency].content.playbook.entries[detail["entry"].as_str().unwrap()];
        let outcomes = detail["outcomes"].as_array().unwrap();
        assert_eq!(outcomes.len(), entry.outcomes.len());
        for outcome in outcomes {
            assert_eq!(
                outcome["returns"],
                json!(entry.outcomes[outcome["name"].as_str().unwrap()])
            );
        }
        seen.insert(dependency.to_owned());
    }
    assert_eq!(seen, books.into_keys().collect::<BTreeSet<_>>());
}

// The installed delivery family exercises the other five kinds. These saved
// read fixtures also cover wait correlation and the loop body projection.
#[tokio::test]
async fn inspector_roundtrips_wait_and_iteration_expressions() {
    use authoring::model::{ContractRef, IterationFailure};
    let (_db, host, api) = api().await;
    let mut saved = artifact();
    let step = |op| Step {
        op,
        edges: BTreeMap::new(),
        on_error: None,
    };
    let next = saved
        .content
        .playbook
        .entries
        .values()
        .next()
        .unwrap()
        .start
        .clone();
    let steps = &mut saved.content.playbook.steps;
    steps.insert(
        "watch".into(),
        step(Operation::Wait {
            event: Some(ContractRef {
                name: "aq.work.changed".into(),
                fingerprint: authoring::source_digest("event"),
            }),
            correlation: BTreeMap::from([(
                "project".into(),
                Expr::literal(json!("fixture-project")),
            )]),
            minimum_revision: None,
            deadline_ms: 10_000,
            bind: "observed".into(),
        }),
    );
    steps.insert(
        "each".into(),
        step(Operation::ForEach {
            collection: Expr::literal(json!(["first", "second"])),
            item: "item".into(),
            body: "watch".into(),
            next,
            max_items: 2,
            concurrency: 1,
            on_failure: IterationFailure::Stop,
        }),
    );
    saved.digest = authoring::source_digest("wait and iterate");
    persist(&host, "iterate", &saved, None).await;
    let (status, graph) = api
        .call("GET", &format!("{LIBRARY}/iterate/graph"), None)
        .await;
    assert_eq!(status, 200, "{graph}");
    assert_graph(&graph, &saved);
    let steps = graph["steps"].as_array().unwrap();
    let watch = steps.iter().find(|s| s["id"] == "watch").unwrap();
    assert_eq!(watch["detail"]["event"], "aq.work.changed");
    assert_eq!(watch["detail"]["deadline_ms"], 10000);
    let correlation = &watch["detail"]["correlation"];
    assert!(
        correlation["text"]
            .as_str()
            .unwrap()
            .contains("fixture-project")
    );
    assert!(correlation["refs"].is_array() && correlation["names"].is_array());
    let each = steps.iter().find(|s| s["id"] == "each").unwrap();
    assert_eq!(each["detail"]["bind"], "item");
    assert_eq!(each["detail"]["body"], json!(["watch"]));
    assert!(
        each["detail"]["items"]["text"]
            .as_str()
            .unwrap()
            .contains("second")
    );
}
