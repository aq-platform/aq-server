use super::*;
pub(super) struct GraphPeer {
    pub(super) writes: Arc<AtomicUsize>,
    pub(super) bodies: Arc<Mutex<Vec<Value>>>,
    pub(super) recovery: Arc<GraphRecovery>,
    pub(super) directory: tempfile::TempDir,
}
impl GraphPeer {
    pub(super) async fn install(
        f: &mut Fixture,
        expected_version: u64,
        graph_status: axum::http::StatusCode,
    ) -> Self {
        // Synthetic Graph peer: counts mutation writes and keeps each body.
        let graph = settlement_owner39::graph_context(f);
        assert_eq!(graph["node"]["version"], json!(expected_version));
        let writes = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let recovery = Arc::new(GraphRecovery {
            write_status: AtomicU16::new(graph_status.as_u16()),
            lookup_status: AtomicU16::new(200),
            has_receipt: AtomicBool::new(false),
            lookups: Mutex::default(),
            active: Mutex::new(graph["node"].clone()),
            context: Mutex::new(graph.clone()),
            cas: AtomicBool::new(false),
            downstream: Mutex::default(),
            ready_reads: Mutex::default(),
        });
        let mut node = graph["node"].clone();
        node["task_state"] = json!("completed");
        node["version"] = json!(node["version"].as_u64().unwrap() + 1);
        node["content_revision"] = json!(node["content_revision"].as_u64().unwrap() + 1);
        let receipt =
            json!({"change_set_id":"00000000-0000-0000-0000-000000000052","results":[node]});
        let (wc, bc, writer, committed) = (
            writes.clone(),
            bodies.clone(),
            recovery.clone(),
            receipt.clone(),
        );
        let reader = recovery.clone();
        let active = recovery.clone();
        let served = recovery.clone();
        let relationships = recovery.clone();
        let readiness = recovery.clone();
        let ready_task = recovery.clone();
        let app = Router::new()
            .route(
                "/v1/workspaces/{workspace}/nodes/{id}",
                axum::routing::get(move |axum::extract::Path((_, id)): axum::extract::Path<(Uuid, Uuid)>| {
                    let node = active.downstream.lock().unwrap().iter()
                        .find(|node| node["id"] == json!(id)).cloned()
                        .unwrap_or_else(|| active.active.lock().unwrap().clone());
                    std::future::ready(([("X-AQ-Graph-API-Version", "1")], Json(node)))
                }),
            )
            .route(
                "/v1/workspaces/{workspace}/nodes/{id}/context",
                axum::routing::get(move || {
                    let context = served.context.lock().unwrap().clone();
                    std::future::ready(([("X-AQ-Graph-API-Version", "1")], Json(context)))
                }),
            )
            .route(
                "/v1/workspaces/{workspace}/nodes/{id}/relationships",
                axum::routing::get(move |axum::extract::Path((workspace, id)): axum::extract::Path<(Uuid, Uuid)>| {
                    let root = relationships.active.lock().unwrap()["id"].clone();
                    let nodes = relationships.downstream.lock().unwrap();
                    let edges: Vec<_> = nodes.iter().filter(|_| root == json!(id))
                        .map(|node| json!({"id":node["id"],"workspace_id":workspace,"source":root,"target":node["id"],
                            "edge_type":"blocks","source_revision":null,"target_revision":null,"version":1,
                            "deleted":false,"created_at":"2026-11-01T00:00:00Z"}))
                        .collect();
                    std::future::ready(([("X-AQ-Graph-API-Version", "1")], Json(json!({
                        "items":edges,"total":edges.len(),"next_cursor":null
                    }))))
                }),
            )
            .route(
                "/v1/workspaces/{workspace}/nodes/{id}/readiness",
                axum::routing::get(move |axum::extract::Path((_, id)): axum::extract::Path<(Uuid, Uuid)>| {
                    let root = readiness.active.lock().unwrap()["id"].clone();
                    let (total, unsatisfied) = if root == json!(id) {
                        let blockers = aq_human_work::blockers(&readiness.context.lock().unwrap(), id).unwrap();
                        let open = blockers.iter().filter(|b| b["satisfied"] != true)
                            .map(|b| b["id"].clone()).collect::<Vec<_>>();
                        (blockers.len(), open)
                    } else {
                        (1, if readiness.has_receipt.load(Ordering::SeqCst) { vec![] } else { vec![root] })
                    };
                    std::future::ready(([("X-AQ-Graph-API-Version", "1")], Json(json!({
                        "ready":unsatisfied.is_empty(),"total_blockers":total,
                        "satisfied_blockers":total - unsatisfied.len(),
                        "unsatisfied_blocker_ids":unsatisfied,"unsatisfied_blockers_truncated":false
                    }))))
                }),
            )
            .route(
                "/v1/workspaces/{workspace}/ready/{id}",
                axum::routing::get(move |axum::extract::Path((_, id)): axum::extract::Path<(Uuid, Uuid)>| {
                    let ready = ready_task.has_receipt.load(Ordering::SeqCst);
                    let items: Vec<_> = ready_task.downstream.lock().unwrap().iter()
                        .filter(|node| ready && node["id"] == json!(id)).cloned().collect();
                    ready_task.ready_reads.lock().unwrap().push((id, !items.is_empty()));
                    std::future::ready(([( "X-AQ-Graph-API-Version", "1")], Json(json!({
                        "items":items,"next_cursor":null
                    }))))
                }),
            )
            .route(
                "/v1/workspaces/{workspace}/mutations",
                post(move |Json(body): Json<Value>| {
                    wc.fetch_add(1, Ordering::SeqCst);
                    bc.lock().unwrap().push(body.clone());
                    if writer.cas.load(Ordering::SeqCst) {
                        let (code, reply) = writer.compare_and_set(&body, &committed);
                        return std::future::ready((code, [("X-AQ-Graph-API-Version", "1")], Json(reply)));
                    }
                    let code = axum::http::StatusCode::from_u16(
                        writer.write_status.load(Ordering::SeqCst),
                    )
                    .unwrap();
                    let reply = if code.is_success() {
                        writer.has_receipt.store(true, Ordering::SeqCst);
                        if let Some(metadata) = body["operations"][0]["patch"]["metadata"].as_object().filter(|metadata| metadata.contains_key("aq:needs")) {
                            let mut active = writer.active.lock().unwrap();
                            active["metadata"] = json!(metadata);
                            active["version"] = json!(active["version"].as_u64().unwrap() + 1);
                            json!({"change_set_id":committed["change_set_id"],"results":[active.clone()]})
                        } else {
                            committed.clone()
                        }
                    } else {
                        json!({"error":"write unavailable"})
                    };
                    std::future::ready((code, [("X-AQ-Graph-API-Version", "1")], Json(reply)))
                }),
            )
            .route(
                "/v1/workspaces/{workspace}/mutations/receipt",
                post(move |Json(body): Json<Value>| {
                    reader.lookups.lock().unwrap().push(body);
                    let code = axum::http::StatusCode::from_u16(
                        reader.lookup_status.load(Ordering::SeqCst),
                    )
                    .unwrap();
                    let reply = if code.is_success() && reader.has_receipt.load(Ordering::SeqCst) {
                        receipt.clone()
                    } else {
                        Value::Null
                    };
                    std::future::ready((code, [("X-AQ-Graph-API-Version", "1")], Json(reply)))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("graph-key");
        std::fs::write(&path, "x".repeat(32)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        f.state.agent_access = Some(Arc::new(
            aq_server::agent_access::Runtime::new(&aq_server::agent_access::AgentAccessConfig {
                graph_url: format!("http://{address}/"),
                graph_token_file: path,
                mutation_actor_id: Some("synthetic-settlement-service".into()),
                credential_ttl_ms: 120000,
            })
            .await
            .unwrap(),
        ));
        Self {
            writes,
            bodies,
            recovery,
            directory,
        }
    }
}

impl GraphRecovery {
    /// Updates the served task when the write expects its current version.
    fn compare_and_set(&self, body: &Value, committed: &Value) -> (axum::http::StatusCode, Value) {
        let mut context = self.context.lock().unwrap();
        let node = &mut context["node"];
        if body["operations"][0]["expected_version"] != node["version"] {
            return (
                axum::http::StatusCode::CONFLICT,
                json!({"error":"version_conflict"}),
            );
        }
        node["task_state"] = body["operations"][0]["patch"]["task_state"].clone();
        node["version"] = json!(node["version"].as_u64().unwrap() + 1);
        node["content_revision"] = json!(node["content_revision"].as_u64().unwrap() + 1);
        self.has_receipt.store(true, Ordering::SeqCst);
        let reply = json!({"change_set_id":committed["change_set_id"],"results":[node.clone()]});
        if node["task_state"] == "active" {
            *self.active.lock().unwrap() = node.clone();
        }
        (axum::http::StatusCode::OK, reply)
    }

    /// An owner's edit of the task in Graph: `edit` changes the served node,
    /// whose version moves.
    pub(super) fn edit_task(&self, edit: impl FnOnce(&mut Value)) {
        let mut context = self.context.lock().unwrap();
        let node = &mut context["node"];
        edit(node);
        node["version"] = json!(node["version"].as_u64().unwrap() + 1);
    }

    pub(super) fn set_task(&self, edit: impl FnOnce(&mut Value)) {
        let mut context = self.context.lock().unwrap();
        edit(&mut context["node"]);
        *self.active.lock().unwrap() = context["node"].clone();
    }
}
