//! Joined server-owner regression. Hosts and Graph/forge HTTP are finite local
//! fixtures; Git commits, scoped pushes, result recording and settlement are real.
use super::*;
use aq_delivery::{external_merge, retained_publication};
use aq_server::profiled_execution::{policies, results, settlement, stopped};
use std::{collections::HashMap, sync::Mutex};

#[path = "forge.rs"]
mod forge;

pub(super) struct Graph {
    writes: Arc<Mutex<HashMap<Uuid, usize>>>,
    child: Uuid,
    parent: Uuid,
    server: tokio::task::JoinHandle<()>,
}
impl Drop for Graph {
    fn drop(&mut self) {
        self.server.abort();
    }
}
impl Graph {
    pub(super) async fn install(case: &mut Case, project: Uuid, child: Uuid) -> Self {
        let parent = case.env.lineage.task_id;
        let upstream = case.graph_url.clone();
        let client = reqwest::Client::new();
        let url = format!(
            "{upstream}/v1/workspaces/{}/nodes/{parent}",
            case.env.lineage.workspace_id
        );
        let mut child_node: Value = client.get(url).send().await.unwrap().json().await.unwrap();
        child_node["id"] = json!(child);
        child_node["title"] = json!("Delivered child task");
        child_node["metadata"] = json!({"aq:project_id":project});
        let child_node = Arc::new(Mutex::new(child_node));
        let receipts = Arc::new(Mutex::new(HashMap::<String, Value>::new()));
        let writes = Arc::new(Mutex::new(HashMap::new()));
        let (w, r, blockers) = (writes.clone(), receipts.clone(), case.blockers.clone());
        let mutation_node = child_node.clone();
        let app = axum::Router::new().route("/v1/workspaces/{workspace}/mutations", axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let op = &body["operations"][0];
            let task: Uuid = serde_json::from_value(op["id"].clone()).unwrap();
            assert!([child, parent].contains(&task));
            assert_eq!(op["patch"]["task_state"], "completed", "{body}");
            let key = body.to_string();
            let mut receipts = r.lock().unwrap();
            let receipt = receipts.entry(key).or_insert_with(|| {
                assert_eq!(op["expected_version"], 1, "completion CAS");
                *w.lock().unwrap().entry(task).or_insert(0) += 1;
                let mut node = mutation_node.lock().unwrap().clone();
                node["id"] = json!(task);
                node["task_state"] = json!("completed");
                node["version"] = json!(2);
                node["content_revision"] = json!(2);
                if task == child {
                    *mutation_node.lock().unwrap() = node.clone();
                    let mut b = blockers.lock().unwrap();
                    assert_eq!(b[0], (child, "active"));
                    b[0].1 = "completed";
                }
                json!({"change_set_id":Uuid::new_v4(),"results":[node]})
            }).clone();
            std::future::ready(([("X-AQ-Graph-API-Version", "1")], axum::Json(receipt)))
        })).fallback(axum::routing::get(move |uri: axum::http::Uri| {
            let (client, upstream, node) = (client.clone(), upstream.clone(), child_node.lock().unwrap().clone());
            async move {
                let path = uri.path();
                let value = if path.contains(&child.to_string()) {
                    if path.ends_with("/context") { json!({"node":node,"nodes":[],"edges":[],"pinned_revisions":[],"truncated":false,"omitted_relationships":{}}) }
                    else if path.ends_with("/readiness") { json!({"ready":true,"total_blockers":0,"satisfied_blockers":0,"unsatisfied_blocker_ids":[],"unsatisfied_blockers_truncated":false}) }
                    else if path.contains("/ready/") { json!({"items":[node],"next_cursor":null}) }
                    else { node }
                } else if path.ends_with("/ready") && node["task_state"] == "active" {
                    // Parent policy initially runs alone; its Graph readiness still
                    // observes the real dependency. Child policy sees its own task.
                    let mut reply: Value = client.get(format!("{upstream}{uri}")).send().await.unwrap().json().await.unwrap();
                    reply["items"].as_array_mut().unwrap().push(node);
                    reply
                } else {
                    client.get(format!("{upstream}{uri}")).send().await.unwrap().json().await.unwrap()
                };
                ([("X-AQ-Graph-API-Version", "1")], axum::Json(value))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        case.env.env.state.agent_access = Some(Arc::new(
            aq_server::agent_access::Runtime::new(&aq_server::agent_access::AgentAccessConfig {
                graph_url: format!("http://{addr}"),
                graph_token_file: case.env.env._dir.path().join("graph-token"),
                credential_ttl_ms: 10000,
                mutation_actor_id: Some("synthetic-m10-settlement-service".into()),
            })
            .await
            .unwrap(),
        ));
        Self {
            writes,
            child,
            parent,
            server,
        }
    }
}

pub(super) async fn deliver_child(
    mut case: Case,
    child: &mut ChildCommits,
    project: Uuid,
    repository: Uuid,
    socket: &Path,
    graph: &Graph,
) -> (Case, Uuid) {
    let original = case
        .env
        .env
        .state
        .config
        .profiled_execution
        .as_ref()
        .unwrap()
        .clone();
    let cfg = Arc::make_mut(
        Arc::make_mut(&mut case.env.env.state.config)
            .profiled_execution
            .as_mut()
            .unwrap(),
    );
    cfg.revision += 1;
    cfg.projects[0].project_id = project;
    cfg.projects[0].source = aq_admission::SourceSelection::Immutable {
        object: aq_admission::ObjectId {
            format: aq_admission::ObjectFormat::Sha1,
            hex: child.b.clone(),
        },
    };
    cfg.projects[0].retention_handle =
        sqlx::query_scalar("SELECT retention_handle FROM profiled_main_syncs WHERE project_id=$1")
            .bind(project)
            .fetch_one(&case.env.env.pool)
            .await
            .unwrap();
    let delivery = Arc::make_mut(&mut case.env.env.state.config)
        .delivery
        .as_mut()
        .unwrap();
    delivery.project_allowlist.insert(project);
    delivery
        .task_allowlist
        .as_mut()
        .unwrap()
        .insert(graph.child);
    policies::install(&case.env.env.state).await.unwrap();
    // No direct completion write: a native child offer/prepare/start/stop/result.
    let mut offer = None;
    for _ in 0..4 {
        let response = aq_server::build_worker_router(case.env.env.state.clone())
            .oneshot(
                axum::http::Request::post("/v1/worker/profiled/poll")
                    .header(
                        "authorization",
                        format!("Bearer {}", case.env.env.credential),
                    )
                    .header("aq-workspace-expansion", "1")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::to_vec(&case.request).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
        let page = aq_profiled_state::git_author::decode_poll_reply(&bytes, &case.request).unwrap();
        if let Some(entry) = page.offers.into_iter().next() {
            offer = Some(entry.native);
            break;
        }
        native_offer::assembled(&case).await;
    }
    let offer = offer.expect("the actual child task must be offered");
    assert_eq!(offer.offered.lifecycle_binding.task_id, graph.child);
    let mut prepared = setup_from(case, offer).await;
    let granted = grant(&prepared).await.unwrap();
    let start = started(&prepared, &granted).await;
    let node_auth = auth(&prepared).await;
    let pool = prepared.case.env.env.pool.clone();
    let state = prepared.case.env.env.state.clone();
    let reference = task_branch(graph.child);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = aq_server::build_worker_router(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let node = Node {
        url: format!(
            "http://{address}{}",
            aq_delivery::git_grant::endpoint(repository)
        ),
        headers: vec![
            format!("Authorization: Bearer {}", prepared.case.env.env.credential),
            format!("aq-attempt: {}", start.binding.attempt_id),
        ],
    };
    // Use the native worker's order: stage and retain the exact LFS range
    // before advancing its task ref. Existing central bytes are reused.
    let transfer = Uuid::new_v4();
    let checkpoint_operation = Uuid::new_v4();
    let transfer_ref = format!("refs/aq-git/transfers/{transfer}");
    git(
        child.upstream.path(),
        &["update-ref", &transfer_ref, &child.t],
    )
    .await;
    let bundle_path = child.upstream.path().join("checkpoint.bundle");
    git(
        child.upstream.path(),
        &[
            "bundle",
            "create",
            "-q",
            bundle_path.to_str().unwrap(),
            &transfer_ref,
            &format!("^{}", child.b),
        ],
    )
    .await;
    let bundle = std::fs::read(bundle_path).unwrap();
    let checkpoint = format!(
        "/v1/git/grants/{}/workspaces/lfs/{repository}/checkpoint",
        start.binding.attempt_id
    );
    let send = |method: &'static str, path: String, bytes: Vec<u8>| {
        let (state, credential) = (state.clone(), prepared.case.env.env.credential.clone());
        async move {
            let response = aq_server::build_worker_router(state)
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri(path)
                        .header("authorization", format!("Bearer {credential}"))
                        .body(axum::body::Body::from(bytes))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let value: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(status, 200, "{value}");
            value
        }
    };
    let range = format!(
        "operation_id={checkpoint_operation}&binding_generation=1&base={}&head={}",
        child.b, child.t
    );
    send(
        "PUT",
        format!(
            "{checkpoint}/bundle?{range}&transfer_id={transfer}&size={}&sha256={}",
            bundle.len(),
            Digest::of(&bundle).as_str()
        ),
        bundle,
    )
    .await;
    let range = serde_json::to_vec(&json!({"operation_id":checkpoint_operation,"binding_generation":1,"base":child.b,"head":child.t})).unwrap();
    let missing = send("POST", checkpoint.clone(), range.clone()).await;
    for object in missing["missing"].as_array().unwrap() {
        let bytes = [asset(false), asset(true)]
            .into_iter()
            .find(|bytes| object["sha256"] == Digest::of(bytes).as_str())
            .unwrap();
        assert_eq!(object["size"], bytes.len());
        let path = format!(
            "{checkpoint}/{}?operation_id={checkpoint_operation}&binding_generation=1&base={}&head={}&size={}",
            object["sha256"].as_str().unwrap(),
            child.b,
            child.t,
            bytes.len()
        );
        assert_eq!(send("PUT", path, bytes).await, *object);
    }
    let accepted = send("POST", checkpoint, range).await;
    assert_eq!(accepted, json!({"missing":[]}));
    let pushed = node
        .push(child.upstream.path(), &format!("{}:{reference}", child.t))
        .await;
    assert!(
        pushed.status.success(),
        "{}",
        String::from_utf8_lossy(&pushed.stderr)
    );
    let report = ResultReport {
        agent_turns: None,
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        report_id: Uuid::new_v4(),
        identity: prepared.case.request.identity.clone(),
        binding: start.binding.clone(),
        supersedes: None,
        outcome: ProcessOutcome::Success,
        stop: native_started::stop_request(&start).evidence,
        source_receipt_ids: vec![],
        pending_effect_ids: vec![],
        conclusion: Label::new("Child task delivered by the local forge fixture").unwrap(),
    };
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("aq-pushed-ref", reference.parse().unwrap());
    headers.insert("aq-pushed-head", child.t.parse().unwrap());
    with_stop_evidence(&prepared.case, async {
        stopped::record(&state, &node_auth, &native_started::stop_request(&start))
            .await
            .unwrap();
        results::record_pushed(&state, &node_auth, &report, &headers)
            .await
            .unwrap();
    })
    .await;
    assert!(
        graph.writes.lock().unwrap().is_empty(),
        "a result alone cannot unblock the parent"
    );
    // The finite forge performs an actual squash at the expected B lease.
    assert_eq!(
        git(child.upstream.path(), &["rev-parse", "main"]).await,
        child.b
    );
    git(child.upstream.path(), &["merge", "--squash", "task"]).await;
    git(
        child.upstream.path(),
        &[
            "commit",
            "-qm",
            "Deliver child task through the forge fixture",
        ],
    )
    .await;
    child.c = git(child.upstream.path(), &["rev-parse", "HEAD"]).await;
    assert_ne!(child.c, child.t);
    assert_eq!(
        git(
            child.upstream.path(),
            &["rev-parse", &format!("{}^{{tree}}", child.c)]
        )
        .await,
        git(
            child.upstream.path(),
            &["rev-parse", &format!("{}^{{tree}}", child.t)]
        )
        .await,
        "the squash must contain the actual child result tree"
    );
    assert_eq!(
        git(child.upstream.path(), &["rev-parse", "HEAD^"]).await,
        child.b
    );
    rpc(socket, repository, "repo.sync", json!({})).await;
    let merge = record_merge(&state, &pool, project, repository, &report, &child.c).await;
    assert_eq!(
        settlement::complete_by_playbook(&state, report.report_id)
            .await
            .unwrap(),
        aq_playbook_domain::delivery_decisions::Settled::Completed
    );
    assert_child_settled(&pool, graph.child, graph).await;
    server.abort();
    let cfg = Arc::make_mut(&mut prepared.case.env.env.state.config);
    let revision = cfg.profiled_execution.as_ref().unwrap().revision + 1;
    let mut restored = (*original).clone();
    restored.revision = revision;
    cfg.profiled_execution = Some(Arc::new(restored));
    policies::install(&prepared.case.env.env.state)
        .await
        .unwrap();
    (prepared.case, merge)
}

async fn record_merge(
    state: &aq_server::AppState,
    pool: &sqlx::PgPool,
    project: Uuid,
    repository: Uuid,
    report: &ResultReport,
    head: &str,
) -> Uuid {
    let digest: String =
        sqlx::query_scalar("SELECT report_digest FROM profiled_result_reports WHERE report_id=$1")
            .bind(report.report_id)
            .fetch_one(pool)
            .await
            .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let identity =
        retained_publication::identity(&mut tx, project, report.report_id, &digest, repository)
            .await
            .unwrap();
    let target = aq_delivery::commands::DeliveryTarget {
        git: GitTarget {
            repository_id: repository,
            binding_generation: 1,
        },
        github: aq_delivery::policy::GitHubRepository {
            owner: "fixture".into(),
            name: repository.to_string(),
        },
        default_branch: "main".into(),
    };
    let merged = external_merge::Merged {
        pull_request: 7,
        url: format!("https://github.com/fixture/{repository}/pull/7"),
        pull_request_head: identity.head.clone(),
        merge_sha: head.into(),
        base_branch: "main".into(),
        required_checks: vec![],
        fit: external_merge::Fit::Exact,
        patches: None,
    };
    let forge = forge::Forge {
        repository: target.github.clone(),
        task_branch: task_branch(identity.task_id)
            .trim_start_matches("refs/heads/")
            .into(),
        pull: aq_delivery::policy::TaskPullRequest {
            pull_request: aq_delivery::policy::PullRequest {
                number: 7,
                url: merged.url.clone(),
                head_sha: identity.head.clone(),
                base_branch: "main".into(),
                base_sha: head.into(),
                state: aq_delivery::policy::PullRequestState::Merged,
                mergeability: aq_delivery::policy::Mergeability::Unknown,
            },
            head_branch: task_branch(identity.task_id)
                .trim_start_matches("refs/heads/")
                .into(),
            merge_sha: Some(head.into()),
        },
    };
    let socket = &state.source_retention.as_ref().unwrap().config.git_socket;
    let delivery =
        aq_delivery::commands::Delivery::new(Arc::new(SocketGit::new(socket)), Arc::new(forge));
    let lineage = external_merge::CentralLineage {
        socket,
        git: target.git.clone(),
    };
    let verified = external_merge::verify(
        &delivery,
        &target,
        &external_merge::Claim {
            identity: &identity,
            source_base: None,
            synced_main: Some(head),
            pull_request: None,
        },
        &lineage,
    )
    .await
    .unwrap();
    let external_merge::Verdict::Merged(merged) = verified else {
        panic!("{verified:?}")
    };
    let operation = Uuid::new_v4();
    let actor = sqlx::query_scalar("SELECT id FROM users WHERE role='owner' LIMIT 1")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let receipt = external_merge::record(
        &mut tx,
        (&target, &identity),
        (operation, actor),
        &merged,
        (state.clock)().timestamp_millis(),
    )
    .await
    .unwrap();
    let replay = external_merge::record(
        &mut tx,
        (&target, &identity),
        (operation, actor),
        &merged,
        (state.clock)().timestamp_millis(),
    )
    .await
    .unwrap();
    assert_eq!(receipt, replay, "lost forge response reuses one receipt");
    tx.commit().await.unwrap();
    operation
}

pub(super) async fn assert_child_settled(pool: &sqlx::PgPool, task: Uuid, graph: &Graph) {
    let row: (i64, i64) = sqlx::query_as("SELECT count(*),count(*) FILTER (WHERE s.disposition='confirmed' AND NOT a.holds_task) FROM profiled_auto_settlements s JOIN execution_attempts a USING(attempt_id) WHERE a.task_id=$1").bind(task).fetch_one(pool).await.unwrap();
    assert_eq!(row, (1, 1));
    assert_eq!(graph.writes.lock().unwrap().get(&task), Some(&1));
}

pub(super) async fn settle_parent(
    state: &aq_server::AppState,
    pool: &sqlx::PgPool,
    seed: &Path,
    socket: &Path,
    report: &ResultReport,
    head: &str,
    graph: &Graph,
) {
    git(seed, &["switch", "-q", "main"]).await;
    git(seed, &["merge", "--squash", head]).await;
    git(seed, &["commit", "-qm", "Deliver parent pin update"]).await;
    let merged = git(seed, &["rev-parse", "HEAD"]).await;
    assert_eq!(
        git(seed, &["rev-parse", "HEAD^{tree}"]).await,
        git(seed, &["rev-parse", &format!("{head}^{{tree}}")]).await
    );
    let project: Uuid = sqlx::query_scalar("SELECT (execution_spec#>>'{lifecycle,project_id}')::uuid FROM profiled_launches WHERE attempt_id=$1")
        .bind(report.binding.attempt_id).fetch_one(pool).await.unwrap();
    let repository: Uuid =
        sqlx::query_scalar("SELECT repository_id FROM delivery_git_grants WHERE attempt_id=$1")
            .bind(report.binding.attempt_id)
            .fetch_one(pool)
            .await
            .unwrap();
    rpc(socket, repository, "repo.sync", json!({})).await;
    record_merge(state, pool, project, repository, report, &merged).await;
    assert_eq!(
        settlement::complete_by_playbook(state, report.report_id)
            .await
            .unwrap(),
        aq_playbook_domain::delivery_decisions::Settled::Completed
    );
    assert_eq!(graph.writes.lock().unwrap().get(&graph.parent), Some(&1));
}

pub(super) async fn assert_settlements(
    state: &aq_server::AppState,
    pool: &sqlx::PgPool,
    child: Uuid,
    parent_report: Uuid,
    graph: &Graph,
) {
    let child_report: Uuid = sqlx::query_scalar("SELECT s.report_id FROM profiled_auto_settlements s JOIN execution_attempts a USING(attempt_id) WHERE a.task_id=$1").bind(child).fetch_one(pool).await.unwrap();
    for report in [child_report, parent_report] {
        assert_eq!(
            settlement::complete_by_playbook(state, report)
                .await
                .unwrap(),
            aq_playbook_domain::delivery_decisions::Settled::Completed
        );
    }
    assert_child_settled(pool, child, graph).await;
    let counts: (i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM profiled_auto_settlements s JOIN execution_attempts a USING(attempt_id) WHERE a.task_id IN ($1,$2) AND s.disposition='confirmed' AND NOT a.holds_task), (SELECT count(*) FROM delivery_merge_evidence WHERE task_id IN ($1,$2))")
        .bind(child).bind(graph.parent).fetch_one(pool).await.unwrap();
    assert_eq!(
        counts,
        (2, 2),
        "one settlement and one merge receipt per task"
    );
    assert_eq!(
        *graph.writes.lock().unwrap(),
        HashMap::from([(child, 1), (graph.parent, 1)])
    );
    println!(
        "M10_JOINED_SETTLEMENT child_settlements=1 parent_settlements=1 child_republished=false graph_completion_writes=2"
    );
}
