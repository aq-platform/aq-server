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
    assert_eq!(
        a.1,
        json!({"entries":original.content.playbook.entries,"steps":original.content.playbook.steps})
    );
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
