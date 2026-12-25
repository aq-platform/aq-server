use crate::common::native_offer::{
    Case, assembled, fail, fail_and_release, poll, poll_offered, setup,
};
use aq_admission::{
    Label, SourceSelection,
    control::{ControlReply, decode_reply},
    startup::NativeOffer,
};
use aq_delivery::main_sync::{self, MainSync, Scope};
use aq_server::{agent_access, source_retention::Runtime};
use base64::Engine;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    task::JoinHandle,
};
use uuid::Uuid;

const PATCH: &[u8] = b"diff --git a/saved b/saved\nnew file mode 100644\n--- /dev/null\n+++ b/saved\n@@ -0,0 +1 @@\n+retained implementation\n";

const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const PARTIAL: &str = "cccccccccccccccccccccccccccccccccccccccc";
const MERGE: &str = "dddddddddddddddddddddddddddddddddddddddd";
const SECOND_MERGE: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const UNRELATED: &str = "ffffffffffffffffffffffffffffffffffffffff";

enum RetainPause {
    ObserveBeforeWait,
    ObserveAfterWait,
}

struct Fixture {
    case: Case,
    remote: Arc<Mutex<&'static str>>,
    requests: Arc<Mutex<Vec<Value>>>,
    // Reveal the blockers after the first context read to exercise the final fence.
    late_blockers: Arc<AtomicBool>,
    context_reads: Arc<AtomicUsize>,
    unavailable_on_old_base: Arc<AtomicBool>,
    blockers: [Uuid; 6],
    retention_fault: Arc<AtomicU8>,
    pause_retain: Arc<Mutex<Option<RetainPause>>>,
    retain_entered: Arc<tokio::sync::Notify>,
    retain_resume: Arc<tokio::sync::Notify>,
    /// `repo.retain_ref` requests still to refuse as aq-git's socket admission
    /// does: `overloaded`, before the operation is journaled (no state).
    retain_busy: Arc<AtomicUsize>,
    task_heads: Arc<Mutex<BTreeMap<String, String>>>,
    /// aq-git's answers to `operation.show` (by target operation) and `retention.inspect`
    /// (by handle) this test sets; an `error` member is answered as aq-git's error.
    central_records: Arc<Mutex<BTreeMap<String, Value>>>,
    tasks: [JoinHandle<()>; 2],
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Fixture {
    async fn new(named_source: bool, sibling_ready: bool) -> Self {
        Self::with_case(setup().await, named_source, sibling_ready, 0).await
    }

    async fn with_case(
        mut case: Case,
        named_source: bool,
        sibling_ready: bool,
        extra: usize,
    ) -> Self {
        let lineage = &case.env.lineage;
        let (workspace, task, sibling) = (lineage.workspace_id, lineage.task_id, case.second_task);
        let repository = case.env.frozen.project.binding.repository_id;
        let root: Value = reqwest::get(format!(
            "{}/v1/workspaces/{workspace}/nodes/{task}",
            case.graph_url
        ))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        let blockers = std::array::from_fn(|_| Uuid::new_v4());
        let [first, second, other_repo, report, parent, outgoing] = blockers;
        let mut sibling_node = root.clone();
        sibling_node["id"] = json!(sibling);
        sibling_node["title"] = json!("Independent sibling");
        sibling_node["metadata"] = json!({"aq:priority": -1});
        let nodes: Vec<_> = blockers
            .iter()
            .map(|id| {
                let mut node = root.clone();
                node["id"] = json!(id);
                node["task_state"] = json!("completed");
                node["title"] = json!(format!("Completed graph task {id}"));
                node
            })
            .collect();
        let edge = |source: Uuid, target: Uuid, kind: &str| {
            json!({
                "id":Uuid::new_v4(), "workspace_id":workspace, "source":source, "target":target,
                "edge_type":kind, "source_revision":null, "target_revision":null, "version":1,
                "deleted":false, "created_at":"2026-01-01T00:00:00Z", "description":null,
            })
        };
        let edges = vec![
            edge(first, task, "blocks"),
            edge(second, task, "blocks"),
            edge(first, second, "blocks"),
            edge(other_repo, task, "blocks"),
            edge(report, task, "blocks"),
            edge(parent, task, "parent-child"),
            edge(task, outgoing, "blocks"),
        ];
        let sibling_context = json!({"node":sibling_node, "nodes":[nodes[4]],
            "edges":[edge(parent, sibling, "parent-child")], "pinned_revisions":[], "truncated":false,"omitted_relationships":{}});
        let full_context = json!({"node":root, "nodes":nodes, "edges":edges,
            "pinned_revisions":[], "truncated":false,"omitted_relationships":{}});
        let initial_context = json!({"node":root, "nodes":[], "edges":[],
            "pinned_revisions":[], "truncated":false,"omitted_relationships":{}});
        let extras: Vec<_> = (0..extra)
            .map(|_| {
                let mut node = root.clone();
                node["id"] = json!(Uuid::new_v4());
                node
            })
            .collect();
        let context_reads = Arc::new(AtomicUsize::new(0));
        let late_blockers = Arc::new(AtomicBool::new(false));
        let (peer_reads, peer_late) = (context_reads.clone(), late_blockers.clone());
        let root = Arc::new(Mutex::new(root));
        let edit_root = root.clone();
        let mutations = axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let op = &body["operations"][0];
            let mut root = edit_root.lock().unwrap();
            assert_eq!(op["op"], "update_node");
            assert_eq!(op["id"], json!(task));
            assert_eq!(op["expected_version"], root["version"]);
            let version = root["version"].as_u64().unwrap() + 1;
            let revision = root["content_revision"].as_u64().unwrap() + 1;
            root.as_object_mut()
                .unwrap()
                .extend(op["patch"].as_object().unwrap().clone());
            root["version"] = json!(version);
            root["content_revision"] = json!(revision);
            let reply = json!({"change_set_id":Uuid::new_v4(),"results":[*root]});
            std::future::ready(([("X-AQ-Graph-API-Version", "1")], axum::Json(reply)))
        });
        let graph =
            axum::Router::new().route("/v1/workspaces/{workspace}/mutations", mutations).fallback(axum::routing::get(move |uri: axum::http::Uri| {
                let root = root.lock().unwrap().clone();
                let reply = if uri.path().ends_with("/ready") {
                    let mut items = vec![&root];
                    items.extend(sibling_ready.then_some(&sibling_node));
                    items.extend(&extras);
                    let further = uri.query().is_some_and(|query| query.contains("cursor="));
                    let next = (!further && items.len() > 8).then_some("more-ready");
                    let page = if further { &items[8..] } else { &items[..items.len().min(8)] };
                    json!({"items":page,"next_cursor":next})
                } else if uri.path().ends_with("/readiness") {
                    let total = if uri.path().ends_with(&format!("/nodes/{task}/readiness")) { 4 } else { 0 };
                    json!({"ready":true,"total_blockers":total,"satisfied_blockers":total,
                        "unsatisfied_blocker_ids":[],"unsatisfied_blockers_truncated":false})
                } else if uri.path().ends_with(&format!("/ready/{task}")) {
                    json!({"items":[root],"next_cursor":null})
                } else if uri.path().ends_with(&format!("/ready/{sibling}")) {
                    let items: Vec<_> =
                        sibling_ready.then_some(&sibling_node).into_iter().collect();
                    json!({"items":items,"next_cursor":null})
                } else if uri.path().ends_with(&format!("/nodes/{task}/context")) {
                    let mut context = match peer_reads.fetch_add(1, Ordering::SeqCst) {
                        0 if peer_late.load(Ordering::SeqCst) => initial_context.clone(),
                        _ => full_context.clone(),
                    };
                    context["node"] = root;
                    context
                } else if uri.path().ends_with(&format!("/nodes/{sibling}/context")) {
                    sibling_context.clone()
                } else if let Some(node) = extras.iter().find(|node| {
                    uri.path().ends_with(&format!("/nodes/{}/context", node["id"].as_str().unwrap()))
                }) {
                    json!({"node":node,"nodes":[],"edges":[],"pinned_revisions":[],"truncated":false,"omitted_relationships":{}})
                } else if uri.path().ends_with("/nodes") {
                    json!({"items":[], "next_cursor":null})
                } else if uri.path().ends_with("/cross-project-dependencies") {
                    // No cross-project edges: echo the queried task, as Graph does.
                    let queried = uri.query().and_then(|q| {
                        q.split('&').find_map(|kv| kv.strip_prefix("task_id="))
                    });
                    json!({"task_id":queried,"version":"1","can_add":true,"items":[],"next_cursor":null})
                } else {
                    root.clone()
                };
                async move { ([("X-AQ-Graph-API-Version", "1")], axum::Json(reply)) }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let graph_task = tokio::spawn(async move { axum::serve(listener, graph).await.unwrap() });
        let state = &mut case.env.env.state;
        state.agent_access = Some(Arc::new(
            agent_access::Runtime::new(&agent_access::AgentAccessConfig {
                graph_url: format!("http://{addr}"),
                graph_token_file: case.env.env._dir.path().join("graph-token"),
                credential_ttl_ms: 10000,
                // Owner task actions need the configured Graph mutation identity.
                mutation_actor_id: Some("synthetic-owner-actions".into()),
            })
            .await
            .unwrap(),
        ));
        case.graph_url = format!("http://{addr}");
        if named_source {
            let mut config = (*state.config).clone();
            config.delivery = Some(aq_delivery::github::DeliveryConfig {
                project_allowlist: [lineage.project_id].into(),
                task_allowlist: Some([task].into()),
                git_http_socket: Some(case.env.env._dir.path().join("ancestry-git-http.sock")),
                ..Default::default()
            });
            let profiled = Arc::make_mut(config.profiled_execution.as_mut().unwrap());
            profiled.revision += 1;
            profiled.projects[0].source = SourceSelection::NamedRef {
                reference: Label::new("refs/heads/main").unwrap(),
            };
            state.config = Arc::new(config);
            aq_server::profiled_execution::policies::install(state)
                .await
                .unwrap();
        }

        let mut config = state.source_retention.as_ref().unwrap().config.clone();
        let original_socket = config.git_socket.clone();
        config.git_socket = case.env.env._dir.path().join("ancestry.sock");
        let listener = tokio::net::UnixListener::bind(&config.git_socket).unwrap();
        state.source_retention = Some(Arc::new(Runtime::new(config).unwrap()));
        let remote = Arc::new(Mutex::new(OLD));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let task_heads = Arc::new(Mutex::new(BTreeMap::<String, String>::new()));
        let peer_heads = task_heads.clone();
        let central_records = Arc::new(Mutex::new(BTreeMap::<String, Value>::new()));
        let peer_records = central_records.clone();
        let retry_patch = Arc::new(Mutex::new(PATCH.to_vec()));
        let peer_patch = retry_patch.clone();
        let unavailable_on_old_base = Arc::new(AtomicBool::new(false));
        let retention_fault = Arc::new(AtomicU8::new(0));
        let pause_retain = Arc::new(Mutex::new(None));
        let retain_entered = Arc::new(tokio::sync::Notify::new());
        let retain_resume = Arc::new(tokio::sync::Notify::new());
        let retain_busy = Arc::new(AtomicUsize::new(0));
        let peer_busy = retain_busy.clone();
        let (peer_fault, peer_pause, peer_entered, peer_resume) = (
            retention_fault.clone(),
            pause_retain.clone(),
            retain_entered.clone(),
            retain_resume.clone(),
        );
        let (peer_remote, peer_requests, peer_unavailable) = (
            remote.clone(),
            requests.clone(),
            unavailable_on_old_base.clone(),
        );
        let clock = state.clock.clone();
        let now = clock().timestamp_millis() as u64;
        let git_task = tokio::spawn(async move {
            let mut pins = BTreeMap::new();
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                let mut line = Vec::new();
                stream.read_until(b'\n', &mut line).await.unwrap();
                let request: Value = serde_json::from_slice(&line).unwrap();
                peer_requests.lock().unwrap().push(request.clone());
                let params = &request["params"];
                let mut reply =
                    json!({"protocol_version":1, "request_id":request["request_id"], "ok":true});
                if let Some(operation) = request.get("operation_id") {
                    reply["operation_id"] = operation.clone();
                }
                let recorded = params["target_operation_id"]
                    .as_str()
                    .or(params["handle_id"].as_str())
                    .and_then(|id| peer_records.lock().unwrap().get(id).cloned())
                    .filter(|_| {
                        matches!(
                            request["operation"].as_str(),
                            Some("operation.show" | "retention.inspect")
                        )
                    });
                if let Some(error) = recorded
                    .as_ref()
                    .map(|r| &r["error"])
                    .filter(|e| e.is_object())
                {
                    reply["ok"] = json!(false);
                    reply["error"] = error.clone();
                    write_reply(stream, &reply).await;
                    continue;
                }
                let result = match request["operation"].as_str().unwrap() {
                    _ if recorded.is_some() => recorded.unwrap(),
                    "capabilities" => json!({"operations":["diff.patch"],
                        "limits":{"diff_patch_bytes":aq_delivery::diff_patch::MAX_PATCH_BYTES}}),
                    "diff.patch" => {
                        let patch = peer_patch.lock().unwrap().clone();
                        assert_eq!(request["repository_id"], json!(repository));
                        assert_eq!(request["expected_binding_generation"], 1);
                        assert_eq!(params["base"], oid(OLD));
                        assert_eq!(params["target"], oid(MERGE));
                        json!({"format":aq_delivery::diff_patch::FORMAT,
                            "base":oid(OLD),"target":oid(MERGE),"size":patch.len(),
                            "sha256":aq_admission::Digest::of(&patch),
                            "patch":{"encoding":"base64","value":base64::engine::general_purpose::STANDARD.encode(&patch)}})
                    }
                    "repo.observation" => {
                        assert_eq!(
                            params,
                            &json!({"refs":["refs/heads/main"],"max_age_ms":30000})
                        );
                        let now = clock().timestamp_millis();
                        json!({"observation_id":Uuid::new_v4(),"binding_generation":1,
                            "started_at_ms":now,"completed_at_ms":now,"refs":{"refs/heads/main":OLD},
                            "covered_refs":["refs/heads/main"],"last_refresh_error":null})
                    }
                    "repo.retain_ref"
                        if peer_busy
                            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                            .is_ok() =>
                    {
                        reply["ok"] = json!(false);
                        reply["error"] = json!({"code":"overloaded","message":"Admission limit reached",
                            "details":{},"retry":"safe_same_operation"});
                        write_reply(stream, &reply).await;
                        continue;
                    }
                    "repo.retain_ref" => {
                        assert_eq!(params, &json!({"ref":"refs/heads/main"}));
                        let head = *peer_remote.lock().unwrap();
                        let pause = peer_pause.lock().unwrap().take();
                        let before = clock().timestamp_millis();
                        if pause.is_some() {
                            peer_entered.notify_one();
                            peer_resume.notified().await;
                        }
                        let observed = match pause {
                            Some(RetainPause::ObserveBeforeWait) => before,
                            _ => clock().timestamp_millis(),
                        };
                        json!({"ref":"refs/heads/main","head":oid(head),
                            "retention_handle":handle(repository, head),"synced_at_ms":observed})
                    }
                    "contains" => {
                        assert_eq!(request["repository_id"], json!(repository));
                        assert_eq!(request["expected_binding_generation"], 1);
                        let ancestor = params["ancestor"]["hex"].as_str().unwrap();
                        let base = params["descendant"]["hex"].as_str().unwrap();
                        assert!(
                            matches!(ancestor, MERGE | SECOND_MERGE | UNRELATED),
                            "{request}"
                        );
                        assert_eq!(
                            params,
                            &json!({"ancestor":oid(ancestor), "descendant":oid(base)})
                        );
                        if base == OLD && peer_unavailable.load(Ordering::SeqCst) {
                            reply["ok"] = json!(false);
                            reply["error"] = json!({"code":"object_missing","message":"merge is not local",
                                "details":{},"retry":"refresh_inputs"});
                            write_reply(stream, &reply).await;
                            continue;
                        }
                        json!({"contains":(base == NEW && ancestor != UNRELATED)
                            || (base == PARTIAL && ancestor == MERGE),"semantics":"strict_commit_ancestry_v1"})
                    }
                    // The common fake's repository, which may also publish to main (a
                    // fast_forward binding's target).
                    "repo.show" => json!({"repository_id":repository,"binding_generation":1,
                        "identity":"synthetic-native-repository","mode":"central","object_format":"sha1",
                        "allowed_targets":["refs/heads/main"]}),
                    "inspect" if peer_fault.load(Ordering::SeqCst) == 3 => {
                        json!({"oid":oid(UNRELATED), "tree":oid(NEW)})
                    }
                    "inspect" => json!({"oid":params["oid"], "tree":oid(NEW)}),
                    "ref.show"
                        if let Some(head) = peer_heads
                            .lock()
                            .unwrap()
                            .get(params["ref"].as_str().unwrap()) =>
                    {
                        json!({"ref":params["ref"],"oid":oid(head)})
                    }
                    "candidate.create" if params["sources"] == json!([]) => {
                        let id = request["operation_id"].as_str().unwrap().to_owned();
                        let base = &params["base"];
                        pins.insert(id.clone(), base["hex"].as_str().unwrap().to_owned());
                        json!({"candidate_id":id,"state":"ready","candidate":base,
                            "clean_prefix":base,"retention_handle":id,"conflict_step":null,
                            "conflicting_paths":[],"conflict_paths_truncated":false,
                            "conflict_path_count":0})
                    }
                    "retention.inspect"
                        if let Some(head) = pins.get(params["handle_id"].as_str().unwrap()) =>
                    {
                        let id = params["handle_id"].as_str().unwrap();
                        json!({"version":1,"id":id,"repository_id":repository,"binding_generation":1,
                            "generation":1,"state":"active","refs":[{"name":format!("refs/aq-git/candidates/{id}/base"),"oid":head}],
                            "release_operation":null,"release_reason":null})
                    }
                    "retention.inspect"
                        if [OLD, PARTIAL, NEW]
                            .into_iter()
                            .any(|head| params["handle_id"] == json!(handle(repository, head))) =>
                    {
                        let head = [OLD, PARTIAL, NEW]
                            .into_iter()
                            .find(|head| params["handle_id"] == json!(handle(repository, head)))
                            .unwrap();
                        let id = handle(repository, head);
                        let fault = if head == NEW {
                            peer_fault.load(Ordering::SeqCst)
                        } else {
                            0
                        };
                        if fault == 1 {
                            reply["ok"] = json!(false);
                            reply["error"] = json!({"code":"state_busy","message":"synthetic read contention",
                                "details":{}, "retry":"safe_same_operation"});
                            write_reply(stream, &reply).await;
                            continue;
                        }
                        let head = if fault == 2 { OLD } else { head };
                        json!({"version":1,"id":id,"repository_id":repository,"binding_generation":1,
                            "generation":1,"state":"active","refs":[{"name":format!("refs/aq-git/checkpoints/{id}"),"oid":head}],
                            "release_operation":null,"release_reason":null})
                    }
                    _ => {
                        let mut upstream =
                            BufReader::new(UnixStream::connect(&original_socket).await.unwrap());
                        upstream.get_mut().write_all(&line).await.unwrap();
                        line.clear();
                        upstream.read_until(b'\n', &mut line).await.unwrap();
                        stream.get_mut().write_all(&line).await.unwrap();
                        continue;
                    }
                };
                reply["result"] = result;
                write_reply(stream, &reply).await;
            }
        });
        if named_source {
            let scope = Scope::new(lineage.project_id, repository, 1, "refs/heads/main");
            main_sync::record(
                &case.env.env.pool,
                &MainSync {
                    schema_version: 1,
                    project_id: scope.project_id,
                    repository_id: scope.repository_id,
                    binding_generation: 1,
                    reference: scope.reference,
                    head: OLD.into(),
                    retention_handle: handle(repository, OLD),
                    synced_at_ms: now - 1,
                },
                now - 1,
            )
            .await
            .unwrap();
        }
        Self {
            case,
            remote,
            requests,
            late_blockers,
            context_reads,
            unavailable_on_old_base,
            blockers,
            retention_fault,
            pause_retain,
            retain_entered,
            retain_resume,
            retain_busy,
            task_heads,
            central_records,
            tasks: [graph_task, git_task],
        }
    }

    async fn insert_merges(&self, same_repository_blockers: bool) {
        let repository = self.case.env.frozen.project.binding.repository_id;
        let project = self.case.env.lineage.project_id;
        let [first, second, other_repo, _, parent, outgoing] = self.blockers;
        for (task, repo, sha) in [
            (first, repository, MERGE),
            (second, repository, SECOND_MERGE),
            (other_repo, Uuid::new_v4(), UNRELATED),
            (parent, repository, UNRELATED),
            (outgoing, repository, UNRELATED),
        ] {
            if !same_repository_blockers && [first, second].contains(&task) {
                continue;
            }
            sqlx::query("INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,pull_request,target,target_ref,expected_head_sha,merge_sha,observed_at_ms)
                        VALUES($1,$2,$3,1,$4,'refs/heads/main',$5,$6,1)")
                .bind(Uuid::new_v4()).bind(project).bind(task)
                .bind(json!({"git":{"repository_id":repo,"binding_generation":1},"github":{"owner":"owner","name":"repo"},"default_branch":"main"}))
                .bind(UNRELATED).bind(sha).execute(&self.case.env.env.pool).await.unwrap();
        }
    }

    /// A result `task` pushed to its task ref in the project's repository
    /// (spec 0016 section 5.2): the record that it has changes to deliver.
    async fn insert_pushed_result(&self, task: Uuid, head: &str) {
        let (attempt, task_ref) = self.insert_base_attempt(task, OLD).await;
        sqlx::query("INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head) VALUES($1,$2,$3,$4)")
            .bind(Uuid::new_v4()).bind(attempt).bind(&task_ref).bind(head)
            .execute(&self.case.env.env.pool).await.unwrap();
        self.task_heads
            .lock()
            .unwrap()
            .insert(task_ref, head.into());
    }

    async fn insert_base_attempt(&self, task: Uuid, base: &str) -> (Uuid, String) {
        let pool = &self.case.env.env.pool;
        let repository = self.case.env.frozen.project.binding.repository_id;
        let attempt = Uuid::new_v4();
        sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,false,'{}')")
            .bind(attempt).bind(task).bind(self.case.env.env.node)
            .bind(Uuid::new_v4()).bind(Uuid::new_v4()).execute(pool).await.unwrap();
        let task_ref = format!("refs/heads/aq/{task}");
        sqlx::query("INSERT INTO delivery_git_grants(attempt_id,repository_id,base,task_ref) VALUES($1,$2,$3,$4)")
            .bind(attempt).bind(repository).bind(base).bind(&task_ref)
            .execute(pool).await.unwrap();
        (attempt, task_ref)
    }

    fn operations(&self, operation: &str) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["operation"] == operation)
            .map(|request| request["params"].clone())
            .collect()
    }

    async fn refusal(&self) -> Option<Value> {
        aq_role_settings::refusals::shown(&self.case.env.env.pool, self.case.env.lineage.task_id)
            .await
    }

    async fn check_source_refusal(&self, expected: &str) {
        let readiness = super::holds::work(&self.case, self.case.env.lineage.task_id).await;
        let refusal = readiness["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .find(|reason| reason["code"] == "source_observation");
        assert_eq!(
            refusal.map(|reason| &reason["reason"]),
            Some(&json!(expected)),
            "{readiness}"
        );
    }

    async fn affected_attempts(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(self.case.env.lineage.task_id)
            .fetch_one(&self.case.env.env.pool)
            .await
            .unwrap()
    }

    async fn granted_base(&self, offer: &NativeOffer) -> Option<String> {
        sqlx::query_scalar("SELECT base FROM delivery_git_grants WHERE attempt_id=$1")
            .bind(offer.offered.lifecycle_binding.attempt_id)
            .fetch_optional(&self.case.env.env.pool)
            .await
            .unwrap()
    }

    /// The task's grant: its base, lease and whether the node merges main first.
    async fn grant(&self, offer: &NativeOffer) -> (String, Option<String>, bool) {
        sqlx::query_as(
            "SELECT base,lease,update_from_main FROM delivery_git_grants WHERE attempt_id=$1",
        )
        .bind(offer.offered.lifecycle_binding.attempt_id)
        .fetch_one(&self.case.env.env.pool)
        .await
        .unwrap()
    }

    /// The task's branch in central aq-git (the fake's bare repository), at a commit of its
    /// own; returns that commit.
    fn task_branch(&self) -> String {
        let state = &self.case.env.env.state;
        let root = &state.source_retention.as_ref().unwrap().config.git_root;
        let repository = self.case.env.frozen.project.binding.repository_id;
        let bare = root
            .join("git-http-repositories")
            .join(repository.to_string());
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&bare)
                .args(["-c", "user.name=t", "-c", "user.email=t@localhost"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        std::fs::create_dir_all(&bare).unwrap();
        git(&["init", "--bare", "--quiet"]);
        let tree = git(&["hash-object", "-t", "tree", "-w", "/dev/null"]);
        let commit = git(&["commit-tree", &tree, "-m", "previous lineage work"]);
        let task = self.case.env.lineage.task_id;
        git(&["update-ref", &format!("refs/heads/aq/{task}"), &commit]);
        commit
    }

    fn unenroll_tasks(&mut self) {
        let mut config = (*self.case.env.env.state.config).clone();
        config.delivery.as_mut().unwrap().task_allowlist = Some(Default::default());
        self.case.env.env.state.config = Arc::new(config);
    }

    async fn offer(&self) -> NativeOffer {
        let (status, body) = poll_offered(&self.case).await;
        assert_eq!(status, 200, "{body}");
        let ControlReply::Poll(mut page) =
            decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
        else {
            panic!("{body}")
        };
        assert_eq!(page.offers.len(), 1, "{body}");
        page.offers.remove(0)
    }
}

async fn research_fixture(in_batch: bool) -> Fixture {
    let case = crate::common::native_offer::setup_with_policy(
        r#"{"schema_version":1,"kind":"aq.default-completion.v1","delivery":"not_required"}"#,
    )
    .await;
    let f = Fixture::with_case(case, true, false, 0).await;
    if in_batch {
        let pool = &f.case.env.env.pool;
        let project = f.case.env.lineage.project_id;
        let score = f.case.env.lineage.task_id;
        let run = f.blockers[0];
        let loop_id = Uuid::new_v4();
        let batch = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO playbook_sources(id,kind,binding,scope,purpose,judgment_purpose,
                 commands,events,capabilities,facts,markdown,revision,updated_at_ms)
             VALUES('research','registered','aq.research','project','Research','research',
                 '[]','[]','[]','[]','# Research',1,1)",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO research_loops(id,project_id,source_id,state,direction,created_at)
             VALUES($1,$2,'research','running','higher_is_better',now())",
        )
        .bind(loop_id)
        .bind(project)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO research_batches(id,loop_id,round,stage,state,deadline_at,spec,
                 chunks_total,chunks_posted,created_at)
             VALUES($1,$2,1,'run','running',now(),'{}',1,1,now())",
        )
        .bind(batch)
        .bind(loop_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO research_tasks(task_id,batch_id,item_index,kind,pair_run,base_task,state)
             VALUES($1,$3,0,'run',NULL,NULL,'finished'),($2,$3,0,'score',$1,$1,'pending')",
        )
        .bind(run)
        .bind(score)
        .bind(batch)
        .execute(pool)
        .await
        .unwrap();
    }
    f
}

#[tokio::test]
async fn a_score_task_blocked_by_an_unmerged_run_is_never_offered() {
    // With the feature enabled the task in the original reproduction offers.
    let f = research_fixture(true).await;
    f.insert_pushed_result(f.blockers[0], MERGE).await;
    if cfg!(feature = "research_loops") {
        assert_offered_from(&f, MERGE).await;
    } else {
        assert_unmerged_blocker_wait(&f).await;
    }
}

#[cfg(feature = "research_loops")]
#[tokio::test]
async fn a_batch_task_starts_from_its_base_tasks_head() {
    let f = research_fixture(true).await;
    f.insert_pushed_result(f.blockers[0], MERGE).await;
    let first = assert_offered_from(&f, MERGE).await;
    assert!(f.operations("ref.show").contains(&json!({
        "ref": aq_delivery::commands::task_branch(f.blockers[0])
    })));

    // A recorded blocker merge makes the old source insufficient on retry.
    // The updated base task branch contains it, while the project's main is
    // still on OLD.
    f.insert_merges(true).await;
    f.insert_pushed_result(f.blockers[0], NEW).await;
    fail_and_release(&f.case, first.offered.lifecycle_binding.attempt_id).await;
    let retry = assert_offered_from(&f, NEW).await;
    assert_ne!(
        retry.offered.lifecycle_binding,
        first.offered.lifecycle_binding
    );
}

#[cfg(feature = "research_loops")]
#[tokio::test]
async fn a_batch_task_whose_base_pushed_nothing_starts_from_the_bases_start() {
    let f = research_fixture(true).await;
    // The run's start and the current configured main differ.
    f.insert_base_attempt(f.blockers[0], NEW).await;
    assert_offered_from(&f, NEW).await;
}

#[tokio::test]
async fn a_task_outside_a_batch_still_requires_landed_blockers() {
    let f = research_fixture(false).await;
    f.insert_pushed_result(f.blockers[0], MERGE).await;
    assert_unmerged_blocker_wait(&f).await;
}

async fn assert_offered_from(f: &Fixture, head: &str) -> NativeOffer {
    // Check assembly once before redelivery so this also fails promptly when
    // the offer is refused.
    let (status, body) = poll(&f.case).await;
    assert_eq!(status, 200, "{body}");
    assembled(&f.case).await;
    let refusal = f.refusal().await;
    assert!(refusal.is_none(), "{refusal:?}");
    let body = if body["body"]["offers"] == json!([]) {
        let (status, body) = poll(&f.case).await;
        assert_eq!(status, 200, "{body}");
        body
    } else {
        body
    };
    let ControlReply::Poll(mut page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    assert_eq!(page.offers.len(), 1, "{body}");
    let offer = page.offers.remove(0);
    assert_eq!(
        offer.offered.lifecycle_binding.task_id,
        f.case.env.lineage.task_id
    );
    let source: String = sqlx::query_scalar(
        "SELECT execution_spec #>> '{source,resolved_object,hex}'
         FROM profiled_launches WHERE attempt_id=$1",
    )
    .bind(offer.offered.lifecycle_binding.attempt_id)
    .fetch_one(&f.case.env.env.pool)
    .await
    .unwrap();
    assert_eq!(source, head);
    assert_eq!(f.grant(&offer).await, (head.into(), None, false));
    offer
}

async fn assert_unmerged_blocker_wait(f: &Fixture) {
    let (status, body) = poll(&f.case).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["body"]["offers"], json!([]));
    assembled(&f.case).await;
    assert!(f.operations("artifact.export").is_empty());
    let reason = f.refusal().await.unwrap();
    assert_eq!(reason["wait"]["reason"], "prerequisite_not_delivered");
    assert_eq!(reason["wait"]["prerequisite"], json!(f.blockers[0]));
}

fn oid(hex: &str) -> Value {
    json!({"algorithm":"sha1","hex":hex})
}

fn handle(repository: Uuid, head: &str) -> Uuid {
    Uuid::new_v5(&repository, head.as_bytes())
}

async fn write_reply(mut stream: BufReader<UnixStream>, reply: &Value) {
    let mut bytes = serde_json::to_vec(reply).unwrap();
    bytes.push(b'\n');
    stream.get_mut().write_all(&bytes).await.unwrap();
}

#[tokio::test]
async fn source_recovery_retries_busy_reads_then_starts_the_independent_task_first() {
    let mut f = Fixture::new(true, true).await;
    super::node_slots::register(&f.case, 2, None).await;
    f.insert_merges(true).await;
    *f.remote.lock().unwrap() = NEW;
    f.retention_fault.store(1, Ordering::SeqCst);

    let sibling = super::node_slots::offered(&f.case, 1).await;
    assert_eq!(
        sibling.offered.lifecycle_binding.task_id,
        f.case.second_task
    );
    f.check_source_refusal("git_read_busy").await;
    assert_eq!(f.affected_attempts().await, 0);
    assert_eq!(
        f.operations("retention.inspect")
            .iter()
            .filter(|params| params["handle_id"]
                == json!(handle(f.case.env.frozen.project.binding.repository_id, NEW)))
            .count(),
        2,
        "one bounded retry for a busy read"
    );
    let (grant, _) = super::hibernation::granted(&mut f.case, &sibling).await;
    let started = super::hibernation::start(&f.case, &grant).await;
    assert_eq!(
        started.binding.attempt_id,
        sibling.offered.lifecycle_binding.attempt_id
    );

    f.retention_fault.store(0, Ordering::SeqCst);
    let affected = super::node_slots::offered(&f.case, 2).await;
    assert_eq!(
        affected.offered.lifecycle_binding.task_id,
        f.case.env.lineage.task_id
    );
    assert_eq!(f.granted_base(&affected).await.as_deref(), Some(NEW));
    assert_eq!(f.affected_attempts().await, 1);
    assert!(f.refusal().await.is_none());
    let (grant, _) = super::hibernation::granted(&mut f.case, &affected).await;
    let started = super::hibernation::start(&f.case, &grant).await;
    assert_eq!(
        started.binding.attempt_id,
        affected.offered.lifecycle_binding.attempt_id
    );
}

#[tokio::test]
async fn source_recovery_refuses_mismatched_retention_without_redoing_the_read() {
    let mut f = Fixture::new(true, false).await;
    f.insert_merges(true).await;
    *f.remote.lock().unwrap() = NEW;
    f.retention_fault.store(2, Ordering::SeqCst);

    for examined in 1..=2 {
        let (status, body) = poll(&f.case).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["body"]["offers"], json!([]));
        assembled(&f.case).await;
        f.check_source_refusal("retained_object_mismatch").await;
        assert_eq!(f.operations("retention.inspect").len(), examined);
        assert_eq!(f.affected_attempts().await, 0);
        assert!(f.operations("artifact.export").is_empty());
        f.case.request.operation_id = Uuid::new_v4();
    }
}

#[tokio::test]
async fn source_recovery_respects_the_task_skip_budget_on_the_worker_route() {
    let f = Fixture::with_case(setup().await, true, false, 8).await;
    f.retention_fault.store(3, Ordering::SeqCst);
    let (status, body) = poll(&f.case).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["body"]["offers"], json!([]));
    assembled(&f.case).await;
    let refusals: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM task_offer_refusals WHERE refusal->>'reason'='commit_mismatch'",
    )
    .fetch_one(&f.case.env.env.pool)
    .await
    .unwrap();
    assert_eq!(refusals, 8, "poll stops at the existing skip budget");
    assert_eq!(f.operations("inspect").len(), 8);
    assert!(f.operations("artifact.export").is_empty());
}

#[tokio::test]
async fn source_recovery_ends_the_poll_at_the_shared_source_read_limit() {
    let f = Fixture::new(true, true).await;
    let permits: Vec<_> =
        std::iter::from_fn(|| aq_machine_control::limits::SOURCE_READS.enter()).collect();
    assert!(!permits.is_empty());
    let (status, body) = poll(&f.case).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["body"]["offers"], json!([]));
    assembled(&f.case).await;
    // Supervisor readback also reads Graph context.
    assert_eq!(f.context_reads.load(Ordering::SeqCst), 1);
    assert!(
        aq_role_settings::refusals::shown(&f.case.env.env.pool, f.case.second_task)
            .await
            .is_none()
    );
    f.check_source_refusal("read_contention").await;
    assert!(f.operations("inspect").is_empty());
    drop(permits);
    let offer = f.offer().await;
    assert_eq!(
        offer.offered.lifecycle_binding.task_id,
        f.case.env.lineage.task_id
    );
    assert_eq!(f.granted_base(&offer).await.as_deref(), Some(OLD));
    assert!(f.refusal().await.is_none());
}

#[tokio::test]
async fn source_recovery_stops_scanning_when_the_shared_git_socket_is_unavailable() {
    let mut f = Fixture::new(true, true).await;
    let state = &mut f.case.env.env.state;
    let original = state.source_retention.as_ref().unwrap().clone();
    let mut unavailable = original.config.clone();
    unavailable.git_socket = f.case.env.env._dir.path().join("unavailable-git.sock");
    state.source_retention = Some(Arc::new(Runtime::new(unavailable).unwrap()));
    let (status, body) = poll(&f.case).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["body"]["offers"], json!([]));
    assembled(&f.case).await;
    // Supervisor readback also reads Graph context.
    assert_eq!(f.context_reads.load(Ordering::SeqCst), 1);
    assert!(
        aq_role_settings::refusals::shown(&f.case.env.env.pool, f.case.second_task)
            .await
            .is_none()
    );
    f.check_source_refusal("git_service_unavailable").await;
    assert!(f.requests.lock().unwrap().is_empty());

    f.case.env.env.state.source_retention = Some(original);
    let offer = super::node_slots::offered(&f.case, 1).await;
    assert_eq!(
        offer.offered.lifecycle_binding.task_id,
        f.case.env.lineage.task_id
    );
}

enum RetainRace {
    Unchanged,
    ExpiredObservation,
    BindingChanged,
    PolicyChanged,
}

async fn delayed_main_retain(race: RetainRace) {
    let mut f = Fixture::new(true, false).await;
    // Local fast-forward normally retains again on final source recheck.
    f.unenroll_tasks();
    let pool = &f.case.env.env.pool;
    sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{publication}',$2) WHERE project_id=$1")
        .bind(f.case.env.lineage.project_id)
        .bind(json!({"mode":"fast_forward","target":"refs/heads/main"}))
        .execute(pool).await.unwrap();
    f.insert_merges(true).await;
    let expired = matches!(race, RetainRace::ExpiredObservation);
    *f.remote.lock().unwrap() = if expired { OLD } else { NEW };
    *f.pause_retain.lock().unwrap() = Some(if expired {
        RetainPause::ObserveBeforeWait
    } else {
        RetainPause::ObserveAfterWait
    });
    let (status, body) = poll(&f.case).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["body"]["offers"], json!([]));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        f.retain_entered.notified(),
    )
    .await
    .expect("the offer must reach Git retention");
    if expired {
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let task = f.case.env.lineage.task_id;
        let readiness = super::holds::work(&f.case, task).await;
        let assembly = &readiness["offer_assembly"];
        assert_eq!(
            assembly["owner_node"],
            json!(f.case.request.identity.node_id)
        );
        assert_eq!(assembly["owner_slot"], 1);
        assert_eq!(
            assembly["poll_operation_id"],
            json!(f.case.request.operation_id)
        );
        assert_eq!(assembly["stage"], "initial source read");
        assert_eq!(assembly["waiting_for"], "repo.retain_ref");
        let retain_operation: Uuid = {
            let requests = f.requests.lock().unwrap();
            let request = requests
                .iter()
                .find(|r| r["operation"] == "repo.retain_ref")
                .unwrap();
            serde_json::from_value(request["operation_id"].clone()).unwrap()
        };
        assert_eq!(assembly["git_operation_id"], json!(retain_operation));
        assert!(assembly["wait_ms"].as_u64().unwrap() > 0);
        assert!(assembly["stage_ms"].as_u64() >= assembly["wait_ms"].as_u64());
        assert_eq!(f.affected_attempts().await, 0);
        *f.remote.lock().unwrap() = NEW;
    }
    if matches!(race, RetainRace::BindingChanged) {
        sqlx::query(
            "UPDATE project_execution_bindings SET revision=revision+1, binding=jsonb_set(binding,'{repository_binding_generation}','2') WHERE project_id=$1",
        )
        .bind(f.case.env.lineage.project_id)
        .execute(pool)
        .await
        .unwrap();
    }
    if matches!(race, RetainRace::PolicyChanged) {
        let mut other_daemon = f.case.env.env.state.clone();
        let config = Arc::make_mut(&mut other_daemon.config);
        let profiled = Arc::make_mut(config.profiled_execution.as_mut().unwrap());
        profiled.revision += 1;
        profiled.projects[0].retention_handle = Uuid::new_v4();
        aq_server::profiled_execution::policies::install(&other_daemon)
            .await
            .unwrap();
    }
    let now = f.case.env.env.time.fetch_add(30_001, Ordering::SeqCst) + 30_001;
    let mut snapshot = f.case.env.input.node.clone();
    snapshot.observed_at_ms = now as u64;
    snapshot.expires_at_ms = now as u64 + 30_000;
    for credential in &mut snapshot.credential_bindings {
        credential.observed_at_ms = snapshot.observed_at_ms;
        credential.expires_at_ms = snapshot.expires_at_ms;
    }
    sqlx::query("UPDATE intelligence_node_snapshots SET snapshot=$2 WHERE node_id=$1")
        .bind(f.case.env.env.node)
        .bind(json!(snapshot))
        .execute(pool)
        .await
        .unwrap();
    let mut availability = f.case.env.manual.clone();
    availability["operation_id"] = json!(Uuid::new_v4());
    availability["sequence"] = json!(2);
    let registry: i64 =
        sqlx::query_scalar("SELECT revision FROM intelligence_registry WHERE singleton")
            .fetch_one(pool)
            .await
            .unwrap();
    availability["expected_revision"] = json!(registry);
    let (status, body) = crate::common::selection::call(
        &f.case.env.env.app,
        "/api/intelligence/observations",
        Some(availability),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    f.retain_resume.notify_one();
    assembled(&f.case).await;
    let retains: Vec<_> = f
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["operation"] == "repo.retain_ref")
        .cloned()
        .collect();
    let expected = if expired { 2 } else { 1 };
    assert_eq!(retains.len(), expected);
    if expired {
        let ids: Vec<Uuid> = retains
            .iter()
            .map(|r| serde_json::from_value(r["operation_id"].clone()).unwrap())
            .collect();
        assert_ne!(ids[0], ids[1]);
        assert!(
            retains[1]["deadline_ms"].as_u64().unwrap()
                < retains[0]["deadline_ms"].as_u64().unwrap()
        );
        let requests = f.requests.lock().unwrap();
        let relevant: Vec<_> = requests
            .iter()
            .filter_map(|request| request["operation"].as_str())
            .filter(|operation| {
                matches!(
                    *operation,
                    "repo.retain_ref" | "contains" | "artifact.export"
                )
            })
            .collect();
        assert!(
            relevant.starts_with(&["repo.retain_ref", "repo.retain_ref", "contains"]),
            "{relevant:?}"
        );
    }
    if matches!(race, RetainRace::BindingChanged | RetainRace::PolicyChanged) {
        assert!(
            f.refusal().await.is_none(),
            "settings races never become readiness holds"
        );
        assert_eq!(f.affected_attempts().await, 0);
        assert!(f.operations("artifact.export").is_empty());
    } else {
        assert_eq!(
            f.affected_attempts().await,
            1,
            "refusal: {:?}",
            f.refusal().await
        );
        let offer = f.offer().await;
        assert_eq!(
            offer.offered.lifecycle_binding.task_id,
            f.case.env.lineage.task_id
        );
        assert_eq!(f.operations("artifact.export")[0]["base"], oid(NEW));
        crate::common::native_offer::accept(
            &f.case,
            &crate::common::native_offer::acceptance(&f.case, &offer),
        )
        .await;
        assert_eq!(
            f.operations("repo.retain_ref").len(),
            expected,
            "recheck and accept reuse the verified head"
        );
    }
}

#[tokio::test]
async fn source_recovery_accepts_one_delayed_retain_with_a_renewed_unchanged_binding() {
    delayed_main_retain(RetainRace::Unchanged).await;
}

#[tokio::test]
async fn source_recovery_retries_an_expired_retain_before_exporting() {
    delayed_main_retain(RetainRace::ExpiredObservation).await;
}

#[tokio::test]
async fn source_recovery_refuses_a_binding_changed_during_delayed_retention() {
    delayed_main_retain(RetainRace::BindingChanged).await;
}

#[tokio::test]
async fn source_recovery_refuses_a_policy_changed_during_delayed_retention() {
    delayed_main_retain(RetainRace::PolicyChanged).await;
}

#[tokio::test]
async fn main_sync_wait_is_retried_after_the_followed_source_recovers() {
    use aq_role_settings::refusals::{self, DeliveryAncestryWait, OfferRefusal, RefusedTask};
    let f = Fixture::new(true, false).await;
    let state = &f.case.env.env.state;
    let task = f.case.env.lineage.task_id;
    let project = f.case.env.lineage.project_id;
    let pool = &f.case.env.env.pool;
    // Simulate the persisted failure surviving deployment with no new Graph event.
    sqlx::query("DELETE FROM profiled_main_syncs WHERE project_id=$1")
        .bind(project)
        .execute(pool)
        .await
        .unwrap();
    refusals::record(
        pool,
        RefusedTask { task, project },
        &OfferRefusal::DeliveryAncestry {
            wait: DeliveryAncestryWait::MainSyncUnavailable,
        },
        (state.clock)().timestamp_millis(),
    )
    .await;
    let mut sweep = agent_access::human::offer_waits::Sweep::default();
    sweep.tick(state).await.unwrap();
    assert!(refusals::shown(pool, task).await.is_some());
    let repository = f.case.env.frozen.project.binding.repository_id;
    let scope = Scope::new(project, repository, 1, "refs/heads/main");
    let clock = || state.clock.as_ref()().timestamp_millis() as u64;
    let follower = main_sync::MainFollower::new(
        pool,
        &state.source_retention.as_ref().unwrap().config.git_socket,
        clock,
    );
    follower.current(&scope).await.unwrap();
    sweep.tick(state).await.unwrap(); // finish the bounded pass
    sweep.tick(state).await.unwrap(); // re-evaluate the persisted failure
    assert!(refusals::shown(pool, task).await.is_none());
    let offer = f.offer().await;
    assert_eq!(offer.offered.lifecycle_binding.task_id, task);
    assert_eq!(f.granted_base(&offer).await.as_deref(), Some(OLD));
}

/// b47d6b62: aq-git refused every initial-source `repo.retain_ref` before
/// journaling it (`overloaded`, no operation state), and each offer minted a new
/// operation that `operation.show` could not find. The offer now retries one
/// operation within a bounded budget, records the bounded refusal, and parks
/// the followed branch: later polls send Git nothing. Once Git admits the
/// retain, the parked operation is replayed and the task is offered and started.
#[tokio::test]
async fn busy_initial_retain_parks_without_new_operations_then_starts_when_git_is_ready() {
    use aq_delivery::main_sync::retain_state;
    let mut f = Fixture::new(true, false).await;
    let pool = f.case.env.env.pool.clone();
    let (project, task) = (f.case.env.lineage.project_id, f.case.env.lineage.task_id);
    let repository = f.case.env.frozen.project.binding.repository_id;
    let scope = Scope::new(project, repository, 1, "refs/heads/main");
    let socket = (f.case.env.env.state.source_retention.as_ref())
        .unwrap()
        .config
        .git_socket
        .clone();
    sqlx::query("DELETE FROM profiled_main_syncs WHERE project_id=$1")
        .bind(project)
        .execute(&pool)
        .await
        .unwrap();
    // The smallest transfer budget Settings allow bounds the busy retries to 1 s.
    let limits = aq_role_settings::delivery::DeliveryLimits {
        git_transfer_timeout_ms: 1_000,
        ..Default::default()
    };
    let saved = sqlx::query("UPDATE role_settings SET delivery_limits=$1 WHERE singleton")
        .bind(serde_json::to_value(limits).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(saved.rows_affected(), 1);
    f.retain_busy.store(usize::MAX, Ordering::SeqCst);
    let retain_ids = |f: &Fixture| -> Vec<Uuid> {
        f.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r["operation"] == "repo.retain_ref")
            .map(|r| serde_json::from_value(r["operation_id"].clone()).unwrap())
            .collect()
    };

    let (status, body) = poll(&f.case).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["body"]["offers"], json!([]));
    assembled(&f.case).await;
    let sent = retain_ids(&f);
    assert!(
        sent.len() >= 3,
        "bounded retries of one operation: {sent:?}"
    );
    let operation = sent[0];
    assert!(sent.iter().all(|id| *id == operation), "{sent:?}");
    let park = retain_state::park(&socket, &scope).expect("the followed branch is parked");
    assert_eq!(park.operation_id, operation);
    assert_eq!(
        f.affected_attempts().await,
        0,
        "never granted, nothing started"
    );

    // Scoped diagnostics name the operation, aq-git's code and the absent state.
    let readiness = super::holds::work(&f.case, task).await;
    let refusal = readiness["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .find(|reason| reason["code"] == "source_observation")
        .unwrap_or_else(|| panic!("{readiness}"));
    assert_eq!(refusal["reason"], "git_read_busy", "{refusal}");
    assert_eq!(refusal["stage"], "initial source read", "{refusal}");
    assert_eq!(refusal["git_operation_id"], json!(operation), "{refusal}");
    assert_eq!(refusal["git_refusal"]["code"], "overloaded", "{refusal}");
    assert!(refusal["git_refusal"].get("operation_state").is_none());
    assert_eq!(
        refusal["git_refusal"]["retry_after_ms"],
        json!(park.until_ms)
    );

    // operation.show answers for the retain operation, for the global and the
    // project's supervisor, and not for another project's supervisor.
    let sibling = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_execution_bindings
         (project_id,revision,binding,validated_at_ms,binding_observation)
         VALUES ($1,1,jsonb_build_object('enabled',true,'repository_id',$2::text,
                                         'repository_binding_generation',1),1,'{}')",
    )
    .bind(sibling)
    .bind(Uuid::new_v4().to_string())
    .execute(&pool)
    .await
    .unwrap();
    let now = (f.case.env.env.state.clock)().timestamp_millis() as u64;
    for (scope_project, expected) in [(None, 200), (Some(project), 200), (Some(sibling), 404)] {
        let token = crate::common::supervisor::session_token(&pool, scope_project, now).await;
        let (status, shown) = show_operation(&f.case, &token, operation).await;
        assert_eq!(status, expected, "{scope_project:?}: {shown}");
        if expected == 200 {
            let data = &shown["data"];
            assert_eq!(data["disposition"], "pending", "{shown}");
            assert_eq!(data["reason"], "overloaded", "{shown}");
            assert_eq!(data["scope"]["project_id"], json!(project), "{shown}");
            assert_eq!(data["subject_refs"][0]["id"], json!(repository), "{shown}");
            assert!(!shown.to_string().contains("Admission limit"), "{shown}");
        }
    }

    // Parked: later polls neither send a Git operation nor hold the assembler.
    for _ in 0..3 {
        let (status, body) = poll(&f.case).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["body"]["offers"], json!([]));
        assembled(&f.case).await;
    }
    assert_eq!(retain_ids(&f), sent, "no new Git operation while parked");
    // Another project's followed branch is not parked.
    let other = Scope::new(sibling, Uuid::new_v4(), 1, "refs/heads/main");
    assert!(retain_state::park(&socket, &other).is_none());

    // Git is ready again. The periodic main sync is the readiness probe: it
    // replays the parked operation, records the head and ends the park. The
    // task is then offered on the retained head and starts.
    f.retain_busy.store(0, Ordering::SeqCst);
    let state = &f.case.env.env.state;
    let synced = main_sync::sync_bound(
        &pool,
        &socket,
        &[(project, "refs/heads/main".into())],
        || state.clock.as_ref()().timestamp_millis() as u64,
    )
    .await
    .unwrap();
    assert_eq!(synced, 1);
    let offer = f.offer().await;
    assert_eq!(offer.offered.lifecycle_binding.task_id, task);
    assert_eq!(f.granted_base(&offer).await.as_deref(), Some(OLD));
    let replayed = retain_ids(&f);
    assert_eq!(replayed.len(), sent.len() + 1, "{replayed:?}");
    assert_eq!(
        replayed.last(),
        Some(&operation),
        "the parked operation is replayed"
    );
    assert!(retain_state::park(&socket, &scope).is_none());
    let (status, shown) = show_operation(
        &f.case,
        &crate::common::supervisor::session_token(&pool, None, now).await,
        operation,
    )
    .await;
    assert_eq!(status, 200, "{shown}");
    assert_eq!(shown["data"]["disposition"], "confirmed", "{shown}");
    let attempt = offer.offered.offer.binding.attempt_id;
    let started = super::lost::running_started(&mut f.case, &offer).await;
    assert_eq!(started.binding.attempt_id, attempt);
}

/// `operation.show` as a supervisor sends it, on the machine listener.
async fn show_operation(c: &Case, token: &str, id: Uuid) -> (u16, Value) {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let response = aq_server::build_worker_router(c.env.env.state.clone())
        .oneshot(
            axum::http::Request::get(format!("/api/v1/operations/{id}"))
                .header("authorization", format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn missing_merge_refreshes_fresh_cache_and_an_independent_sibling_can_offer() {
    let f = Fixture::new(true, true).await;
    f.insert_merges(true).await;
    let offer = f.offer().await;
    assert_eq!(offer.offered.lifecycle_binding.task_id, f.case.second_task);
    assert_eq!(f.granted_base(&offer).await, None);
    assert!(!f.operations("repo.observation").is_empty());
    assert_eq!(f.operations("repo.retain_ref").len(), 1);
    assert_eq!(
        f.operations("contains").len(),
        2,
        "checked both cached and refreshed head"
    );
    assert_eq!(
        f.operations("artifact.export").len(),
        1,
        "only the sibling exported"
    );
    let reason = f.refusal().await.unwrap();
    assert_eq!(reason["code"], "delivery_ancestry_wait");
    assert_eq!(reason["wait"]["reason"], "merge_missing_from_base");
    assert_eq!(reason["wait"]["base"], OLD);
}

#[tokio::test]
async fn a_new_blocker_preserves_the_unlinked_export_and_replay_keeps_the_published_offer() {
    let mut f = Fixture::new(true, false).await;
    f.insert_merges(true).await;
    f.late_blockers.store(true, Ordering::SeqCst);
    for (expected_retains, expected_wait) in
        [(1, "merge_missing_from_base"), (2, "ancestry_unavailable")]
    {
        f.unavailable_on_old_base
            .store(expected_retains == 2, Ordering::SeqCst);
        let (status, body) = poll(&f.case).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["body"]["offers"], json!([]));
        assembled(&f.case).await;
        assert_eq!(f.operations("repo.retain_ref").len(), expected_retains);
        assert_eq!(f.operations("artifact.export").len(), 1);
        let refusal = f.refusal().await.unwrap();
        assert_eq!(refusal["wait"]["reason"], expected_wait);
        assert_eq!(refusal["wait"]["base"], OLD);
    }
    let exports = || async {
        sqlx::query_as::<_, (Uuid, String, String, i64)>(
            "SELECT operation_id, state, convert_from(request_bytes,'UTF8')::jsonb #>> '{base,hex}' AS base,
                    charged_bytes
             FROM profiled_source_exports ORDER BY base",
        )
        .fetch_all(&f.case.env.env.pool)
        .await
        .unwrap()
    };
    let initial_exports = exports().await;
    let [(_, state, base, charged)] = initial_exports.as_slice() else {
        panic!("expected one export, got {initial_exports:?}");
    };
    assert_eq!(state, "verified");
    assert_eq!(base, OLD);
    assert!(*charged > 0);

    // The same head can reuse the export even if the blocker reappears at the final Graph read.
    f.context_reads.store(0, Ordering::SeqCst);
    let (status, body) = poll(&f.case).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["body"]["offers"], json!([]));
    assembled(&f.case).await;
    assert_eq!(f.context_reads.load(Ordering::SeqCst), 2);
    assert_eq!(f.affected_attempts().await, 0);
    assert_eq!(f.operations("artifact.export").len(), 1);
    assert_eq!(exports().await, initial_exports);

    // aq-git may not know the prerequisite object until it syncs from origin.
    *f.remote.lock().unwrap() = NEW;
    let offered = f.offer().await;
    assert_eq!(
        offered.offered.lifecycle_binding.task_id,
        f.case.env.lineage.task_id
    );
    assert_eq!(
        f.operations("artifact.export")
            .iter()
            .map(|params| &params["base"]["hex"])
            .collect::<Vec<_>>(),
        vec![&json!(OLD), &json!(NEW)]
    );
    let current_exports = exports().await;
    let [old, (operation, state, base, charged)] = current_exports.as_slice() else {
        panic!("expected two exports, got {current_exports:?}");
    };
    assert_eq!(old, &initial_exports[0]);
    assert_eq!(state, "verified");
    assert_eq!(base, NEW);
    assert!(*charged > 0);
    let linked_operation: Uuid = sqlx::query_scalar(
        "SELECT operation_id FROM profiled_launch_source_exports WHERE attempt_id=$1",
    )
    .bind(offered.offered.lifecycle_binding.attempt_id)
    .fetch_one(&f.case.env.env.pool)
    .await
    .unwrap();
    assert_eq!(linked_operation, *operation);
    assert_eq!(f.granted_base(&offered).await.as_deref(), Some(NEW));
    for sha in [MERGE, SECOND_MERGE] {
        assert!(
            f.operations("contains")
                .contains(&json!({"ancestor":oid(sha), "descendant":oid(NEW)}))
        );
    }
    assert!(f.refusal().await.is_none());
    let before_replay = f.requests.lock().unwrap().len();
    f.unenroll_tasks();
    let replay = f.offer().await;
    assert_eq!(replay.offered.offer, offered.offered.offer);
    assert_eq!(f.granted_base(&replay).await.as_deref(), Some(NEW));
    assert_eq!(f.requests.lock().unwrap().len(), before_replay);
}

#[tokio::test]
async fn immutable_legacy_source_keeps_its_offer_and_export_identity() {
    let f = Fixture::new(false, false).await;
    f.insert_merges(false).await;
    let offered = f.offer().await;
    assert_eq!(
        offered.offered.lifecycle_binding.task_id,
        f.case.env.lineage.task_id
    );
    assert!(f.operations("contains").is_empty());
    assert!(f.operations("repo.retain_ref").is_empty());
    assert_eq!(f.operations("artifact.export")[0]["base"], oid(OLD));
    assert_eq!(f.offer().await.offered.offer, offered.offered.offer);
    assert_eq!(f.granted_base(&offered).await, None);
    assert_eq!(f.operations("artifact.export").len(), 1);
    assert!(f.refusal().await.is_none());
}

#[tokio::test]
async fn unenrolled_named_source_refreshes_its_legacy_base_without_a_git_grant() {
    let mut f = Fixture::new(true, false).await;
    f.unenroll_tasks();
    f.insert_merges(true).await;
    let (status, body) = poll(&f.case).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["body"]["offers"], json!([]));
    assembled(&f.case).await;
    assert_eq!(f.operations("repo.retain_ref").len(), 1);
    assert!(f.operations("artifact.export").is_empty());
    assert_eq!(f.refusal().await.unwrap()["wait"]["base"], OLD);

    *f.remote.lock().unwrap() = NEW;
    let offered = f.offer().await;
    assert_eq!(
        offered.offered.lifecycle_binding.task_id,
        f.case.env.lineage.task_id
    );
    assert_eq!(f.granted_base(&offered).await, None);
    assert_eq!(f.operations("artifact.export")[0]["base"], oid(NEW));
    for sha in [MERGE, SECOND_MERGE] {
        assert!(
            f.operations("contains")
                .contains(&json!({"ancestor":oid(sha), "descendant":oid(NEW)}))
        );
    }
    assert!(f.refusal().await.is_none());
}

#[tokio::test]
async fn unenrolled_stale_immutable_dependent_waits_without_refreshing_its_base() {
    let f = Fixture::new(false, true).await;
    f.insert_merges(true).await;
    let sibling = f.offer().await;
    assert_eq!(
        sibling.offered.lifecycle_binding.task_id,
        f.case.second_task
    );
    assert_eq!(f.granted_base(&sibling).await, None);
    assert!(f.operations("repo.retain_ref").is_empty());
    let checks = f.operations("contains");
    assert_eq!(
        checks.len(),
        1,
        "only the dependent needs an ancestry check"
    );
    assert_eq!(checks[0]["descendant"], oid(OLD));
    assert_eq!(
        f.operations("artifact.export").len(),
        1,
        "only the sibling exported"
    );
    let reason = f.refusal().await.unwrap();
    assert_eq!(reason["code"], "delivery_ancestry_wait");
    assert_eq!(reason["wait"]["reason"], "merge_missing_from_base");
    assert_eq!(reason["wait"]["base"], OLD);
}

#[tokio::test]
async fn a_completed_blocker_whose_pushed_result_is_not_merged_keeps_its_dependent_waiting() {
    let f = Fixture::new(true, false).await;
    let [first, second, ..] = f.blockers;
    // `first` and `second` pushed results; the report-only blocker pushed none.
    f.insert_pushed_result(first, UNRELATED).await;
    f.insert_pushed_result(second, UNRELATED).await;
    f.insert_merges(false).await;
    let (status, body) = poll(&f.case).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["body"]["offers"], json!([]));
    assembled(&f.case).await;
    assert!(f.operations("artifact.export").is_empty());
    let reason = f.refusal().await.unwrap();
    assert_eq!(reason["code"], "delivery_ancestry_wait");
    assert_eq!(reason["wait"]["reason"], "prerequisite_not_delivered");
    // Both blockers are undelivered; the wait names the lowest task id.
    assert_eq!(reason["wait"]["prerequisite"], json!(first.min(second)));
    assert!(
        !f.operations("contains").is_empty(),
        "an unreceipted result must be checked against main"
    );

    // Once the merges are recorded and the base contains them, it starts.
    f.insert_merges(true).await;
    *f.remote.lock().unwrap() = NEW;
    let offered = f.offer().await;
    assert_eq!(
        offered.offered.lifecycle_binding.task_id,
        f.case.env.lineage.task_id
    );
    assert_eq!(f.granted_base(&offered).await.as_deref(), Some(NEW));
    assert!(f.refusal().await.is_none());
}

#[tokio::test]
async fn pr_merged_prerequisite_chain_repairs_persisted_waits_without_edge_removal() {
    use aq_role_settings::refusals::{
        self, DeliveryAncestryWait as Wait, OfferRefusal, RefusedTask,
    };
    let f = Fixture::new(true, false).await;
    let [first, second, ..] = f.blockers;
    // Graph has first -> second -> dependent, plus first -> dependent.
    // Model supervisor task.complete citing externally merged PRs: Graph marks
    // both completed without recording an AQ delivery receipt. An earlier
    // attempt's unmerged head was superseded when the first PR was rebased.
    f.insert_pushed_result(first, UNRELATED).await;
    sqlx::query("UPDATE delivery_pushed_results SET created_at=now()-interval '1 day' WHERE attempt_id IN (SELECT attempt_id FROM execution_attempts WHERE task_id=$1)")
        .bind(first).execute(&f.case.env.env.pool).await.unwrap();
    f.insert_pushed_result(first, MERGE).await;
    f.insert_pushed_result(second, SECOND_MERGE).await;
    let state = &f.case.env.env.state;
    let task = f.case.env.lineage.task_id;
    refusals::record(
        &f.case.env.env.pool,
        RefusedTask {
            task,
            project: f.case.env.lineage.project_id,
        },
        &OfferRefusal::DeliveryAncestry {
            wait: Wait::PrerequisiteNotDelivered {
                prerequisite: first,
            },
        },
        (state.clock)().timestamp_millis(),
    )
    .await;
    // Repair runs without an offer or Graph revision change. Delivery of only
    // the first PR must move the wait to the second, preserving every edge.
    *f.remote.lock().unwrap() = PARTIAL;
    let mut sweep = agent_access::human::offer_waits::Sweep::default();
    sweep.tick(state).await.unwrap();
    let reason = f.refusal().await.unwrap();
    assert_eq!(reason["wait"]["reason"], "prerequisite_not_delivered");
    assert_eq!(reason["wait"]["prerequisite"], json!(second));
    assert!(f.operations("artifact.export").is_empty());

    *f.remote.lock().unwrap() = NEW;
    sweep.tick(state).await.unwrap(); // finish the bounded pass
    sweep.tick(state).await.unwrap(); // retry the remaining prerequisite
    assert!(f.refusal().await.is_none());
    let offer = f.offer().await;
    assert_eq!(offer.offered.lifecycle_binding.task_id, task);
    assert_eq!(f.granted_base(&offer).await.as_deref(), Some(NEW));
    for head in [MERGE, SECOND_MERGE] {
        assert!(
            f.operations("contains")
                .contains(&json!({"ancestor":oid(head),"descendant":oid(NEW)}))
        );
    }
    let receipts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM delivery_merge_evidence WHERE task_id=ANY($1)")
            .bind(vec![first, second])
            .fetch_one(&f.case.env.env.pool)
            .await
            .unwrap();
    assert_eq!(receipts, 0, "admission does not invent a delivery receipt");
}

#[tokio::test]
async fn unchanged_and_report_only_blockers_are_satisfied_at_once() {
    let f = Fixture::new(true, false).await;
    // A completed approval can have a result at its offered base; there is no code to land.
    f.insert_pushed_result(f.blockers[0], OLD).await;
    let offered = f.offer().await;
    assert_eq!(
        offered.offered.lifecycle_binding.task_id,
        f.case.env.lineage.task_id
    );
    assert!(f.operations("contains").is_empty());
    assert!(f.refusal().await.is_none());
}

#[tokio::test]
async fn settings_can_stop_requiring_landed_results() {
    let f = Fixture::new(true, false).await;
    let [first, ..] = f.blockers;
    f.insert_pushed_result(first, UNRELATED).await;
    let pool = &f.case.env.env.pool;
    let limits = aq_role_settings::delivery::DeliveryLimits {
        require_landed_results: false,
        ..Default::default()
    };
    aq_role_settings::save_delivery_limits(
        aq_role_settings::Writer::new(pool, f.case.env.actor, 1).edit(0, Uuid::new_v4()),
        &limits,
    )
    .await
    .unwrap();
    let offered = f.offer().await;
    assert_eq!(
        offered.offered.lifecycle_binding.task_id,
        f.case.env.lineage.task_id
    );
    assert!(f.refusal().await.is_none());
}

/// The task's first attempt ran on a base before its blockers' merges, and its attempt failed.
/// Then the merges land and main moves on.
async fn failed_before_the_merges(f: &Fixture) -> NativeOffer {
    let first = f.offer().await;
    assert_eq!(
        first.offered.lifecycle_binding.task_id,
        f.case.env.lineage.task_id
    );
    assert_eq!(f.granted_base(&first).await.as_deref(), Some(OLD));
    f.insert_merges(true).await;
    *f.remote.lock().unwrap() = NEW;
    first
}

/// A replacement whose retained base lacks a satisfied blocker's merge observes the moving ref
/// as a new offer does: a new export of a base with the merge, and its task branch (the
/// predecessor's work) merges main before the agent starts.
#[tokio::test]
async fn a_replacement_after_a_blocker_merge_gets_a_base_containing_the_merge() {
    use aq_server::profiled_execution::replacement::{self, Assessment};
    let f = Fixture::new(true, false).await;
    let first = failed_before_the_merges(&f).await;
    let predecessor = first.offered.lifecycle_binding.attempt_id;
    fail_and_release(&f.case, predecessor).await;
    let branch = f.task_branch();
    let state = &f.case.env.env.state;
    let now = (state.clock)().timestamp_millis() as u64;
    let task = f.case.env.lineage.task_id;
    let Assessment::Replace(r) = replacement::assess_task(state, task, now).await.unwrap() else {
        panic!("the failed attempt is replaced");
    };
    assert_eq!(r.predecessor, predecessor);
    let second = f.offer().await;
    assert_eq!(second.offered.lifecycle_binding.task_id, task);
    assert_eq!(f.grant(&second).await, (NEW.into(), Some(branch), true));
    let bases: Vec<_> = f
        .operations("artifact.export")
        .iter()
        .map(|p| p["base"].clone())
        .collect();
    assert_eq!(
        bases,
        [oid(OLD), oid(NEW)],
        "a new export of the moving ref"
    );
    // The retained base was checked first and lacks a merge (the check stops at the first).
    let checked = f.operations("contains");
    assert!(
        checked.iter().any(|c| c["descendant"] == oid(OLD)),
        "{checked:?}"
    );
}

#[tokio::test]
async fn replacement_refreshes_for_pr_merged_blockers_without_delivery_receipts() {
    let f = Fixture::new(true, false).await;
    let first = f.offer().await;
    assert_eq!(f.granted_base(&first).await.as_deref(), Some(OLD));
    f.insert_pushed_result(f.blockers[0], MERGE).await;
    f.insert_pushed_result(f.blockers[1], SECOND_MERGE).await;
    *f.remote.lock().unwrap() = NEW;
    fail_and_release(&f.case, first.offered.lifecycle_binding.attempt_id).await;
    let branch = f.task_branch();
    let second = f.offer().await;
    assert_eq!(
        second.offered.lifecycle_binding.task_id,
        f.case.env.lineage.task_id
    );
    assert_eq!(f.grant(&second).await, (NEW.into(), Some(branch), true));
    assert!(f.refusal().await.is_none());
}

/// A replacement whose retained base already contains every blocker merge keeps it: the exact
/// retained export, and its task branch as it is.
#[tokio::test]
async fn a_replacement_whose_base_contains_every_blocker_merge_keeps_its_retained_base() {
    let f = Fixture::new(true, false).await;
    f.insert_merges(true).await;
    *f.remote.lock().unwrap() = NEW;
    let first = f.offer().await;
    assert_eq!(f.granted_base(&first).await.as_deref(), Some(NEW));
    fail_and_release(&f.case, first.offered.lifecycle_binding.attempt_id).await;
    let branch = f.task_branch();
    let second = f.offer().await;
    assert_eq!(
        second.offered.lifecycle_binding.task_id,
        f.case.env.lineage.task_id
    );
    assert_eq!(f.grant(&second).await, (NEW.into(), Some(branch), false));
    assert_eq!(
        f.operations("artifact.export").len(),
        1,
        "the retained export is reused"
    );
}

/// An owner's disposition ends the attempt's lineage: the active task is offered again as a
/// first attempt on the moving ref, and the disposed attempt is never replaced.
#[tokio::test]
async fn abandon_then_reschedule_offers_a_new_attempt_on_the_moving_ref() {
    use aq_server::profiled_execution::replacement::{self, Assessment};
    let f = Fixture::new(true, false).await;
    let first = failed_before_the_merges(&f).await;
    let disposed = first.offered.lifecycle_binding.attempt_id;
    fail(&f.case, disposed).await;
    let (pool, task) = (&f.case.env.env.pool, f.case.env.lineage.task_id);
    // Synthetic disposition (guards bypassed): `stopped_dispositions` covers the owner route.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_stopped_dispositions(attempt_id,task_id,operation_id,actor_id,receipt) VALUES($1,$2,$3,$4,'{}')")
        .bind(disposed).bind(task).bind(Uuid::new_v4()).bind(f.case.env.actor)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(disposed)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let state = &f.case.env.env.state;
    let now = (state.clock)().timestamp_millis() as u64;
    assert_eq!(
        replacement::assess_task(state, task, now).await.unwrap(),
        Assessment::Fresh
    );
    let branch = f.task_branch();
    let second = f.offer().await;
    assert_eq!(second.offered.lifecycle_binding.task_id, task);
    assert_ne!(second.offered.lifecycle_binding.attempt_id, disposed);
    assert_eq!(f.grant(&second).await, (NEW.into(), Some(branch), true));
    let released: i64 =
        sqlx::query_scalar("SELECT count(*) FROM profiled_replacement_releases WHERE task_id=$1")
            .bind(task)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(released, 0, "the disposed attempt is not replaced");
}

/// `task.retry` with `fresh` is accepted for a task whose last base lacks a blocker's merge: it
/// releases the attempt, and its replacement starts from a base with the merge.
#[tokio::test]
async fn a_fresh_retry_is_accepted_when_the_last_base_lacks_a_blocker_merge() {
    let f = Fixture::new(true, false).await;
    let first = failed_before_the_merges(&f).await;
    let predecessor = first.offered.lifecycle_binding.attempt_id;
    fail(&f.case, predecessor).await;
    let (status, body) =
        super::holds::retry_with(&f.case, Uuid::new_v4(), Some("P6 merged"), true).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    let holding: bool =
        sqlx::query_scalar("SELECT holds_task FROM execution_attempts WHERE attempt_id=$1")
            .bind(predecessor)
            .fetch_one(&f.case.env.env.pool)
            .await
            .unwrap();
    assert!(!holding, "the retry released the predecessor");
    let second = f.offer().await;
    assert_eq!(f.granted_base(&second).await.as_deref(), Some(NEW));
}

async fn pushed_result_fixture() -> (Fixture, NativeOffer) {
    let mut f = Fixture::new(true, false).await;
    super::holds::owner_actions(&mut f.case).await;
    let task = f.case.env.lineage.task_id;
    let pool = f.case.env.env.pool.clone();
    crate::common::roles::save(
        &pool,
        f.case.env.actor,
        aq_profiles::roles::Kind::Execution,
        "sandbox",
        &crate::common::roles::execution(32768),
    )
    .await;
    let first = f.offer().await;
    assert_eq!(f.granted_base(&first).await.as_deref(), Some(OLD));
    f.task_heads
        .lock()
        .unwrap()
        .insert(aq_delivery::commands::task_branch(task), MERGE.into());
    (f, first)
}

#[tokio::test]
async fn quarantined_cancelled_result_retry_recovers_and_offers_the_retained_head() {
    for outcome in [
        aq_admission::transport::ProcessOutcome::Failed,
        aq_admission::transport::ProcessOutcome::Cancelled,
    ] {
        quarantined_result_retry(outcome).await;
    }
}

async fn quarantined_result_retry(outcome: aq_admission::transport::ProcessOutcome) {
    use super::handoff::{self, Completion};
    use aq_server::profiled_execution::{cancellation, replacement};

    let (mut f, first) = pushed_result_fixture().await;
    let grant = handoff::granted(&mut f.case, &first).await;
    let start = handoff::start(&f.case, &grant).await;
    let pool = f.case.env.env.pool.clone();
    let task = f.case.env.lineage.task_id;
    let predecessor = first.offered.lifecycle_binding.attempt_id;
    let now = (f.case.env.env.state.clock)().timestamp_millis();
    let cancel = Uuid::new_v4();
    sqlx::query("INSERT INTO stall_quarantines(attempt_id,lineage_id,reason,escalation,held,action_id,created_at_ms) VALUES($1,$2,'harness_silence','owner','{}',$3,$4)")
        .bind(predecessor).bind(task).bind(cancel).bind(now)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO task_holds(comment_id,project_id,task_id,attempt_id,attempts,reason,comment_body,held_at) VALUES($1,$2,$3,$4,1,'stall_quarantined','Harness silence',to_timestamp($5::bigint/1000.0))")
        .bind(Uuid::new_v4()).bind(f.case.env.lineage.project_id).bind(task).bind(predecessor).bind(now)
        .execute(&pool).await.unwrap();
    cancellation::cancel(
        &f.case.env.env.state,
        predecessor,
        cancel,
        "harness_silence",
    )
    .await
    .unwrap();
    let report =
        handoff::record_result_after_start(&f.case, &start, MERGE, Completion::Pushed(outcome))
            .await;
    let (revoked, cancellation, stop, pushed): (bool, String, String, String) = sqlx::query_as(
        "SELECT (h.state->>'revoked')::boolean,h.state->>'cancellation_id',
                h.state#>>'{stop,kind}',p.head
         FROM profiled_authority_hot h JOIN delivery_pushed_results p USING(attempt_id)
         JOIN profiled_cancelled_settlements c USING(attempt_id)
         WHERE h.attempt_id=$1 AND p.report_id=$2
           AND c.stop_receipt_digest=h.state#>>'{stop,receipt,digest}'",
    )
    .bind(predecessor)
    .bind(report)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(revoked);
    assert_eq!(cancellation, cancel.to_string());
    assert_eq!(stop, "stopped");
    assert_eq!(pushed, MERGE);
    let facts = || async {
        sqlx::query_as::<_, (String, String)>("SELECT state#>>'{retention,kind}',state#>>'{effects,kind}' FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(predecessor).fetch_one(&pool).await.unwrap()
    };
    assert_eq!(facts().await, ("pending".into(), "unknown".into()));
    assert_eq!(
        replacement::assess_task(&f.case.env.env.state, task, now as u64)
            .await
            .unwrap(),
        replacement::Assessment::Blocked("stall_quarantined")
    );
    let operation = Uuid::new_v4();
    for _ in 0..2 {
        let (status, receipt) = super::holds::retry_with(
            &f.case,
            operation,
            Some("Harness silence resolved; resume retained work"),
            false,
        )
        .await;
        assert_eq!(status, 200, "{receipt}");
        assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
    }
    assert_eq!(facts().await, ("retained".into(), "quiescent".into()));
    let releases: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM profiled_replacement_releases WHERE attempt_id=$1",
    )
    .bind(predecessor)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(releases, 1);
    let mut conn = pool.acquire().await.unwrap();
    let overrides = aq_machine_control::holds::overrides(&mut conn, task)
        .await
        .unwrap();
    assert_eq!(overrides.len(), 1);
    assert_eq!(overrides[0].hold_code, "stall_quarantined");
    drop(conn);

    // Run the real native poll, export, publication, acceptance and grant paths.
    let second = f.offer().await;
    let successor = &second.offered.offer.binding;
    assert_ne!(successor.attempt_id, predecessor);
    assert_eq!(
        successor.assignment_generation,
        first.offered.offer.binding.assignment_generation + 1
    );
    let (base, lease, update_from_main) = f.grant(&second).await;
    assert_eq!(base, OLD);
    assert!(!update_from_main);
    assert_eq!(
        lease.as_deref(),
        Some(MERGE),
        "the worker starts at the retained task head"
    );
    let granted = super::handoff::granted(&mut f.case, &second).await;
    assert_eq!(
        granted.original.grant.binding.attempt_id,
        successor.attempt_id
    );
    assert_eq!(f.affected_attempts().await, 2);
    assert_eq!(
        f.task_heads
            .lock()
            .unwrap()
            .get(&aq_delivery::commands::task_branch(task))
            .map(String::as_str),
        Some(MERGE)
    );
}

/// Plan task R23. The stall sweep stops a silent attempt below the lineage's replacement
/// ceiling without a quarantine or a hold. Once the stop is proven and the stopped attempt's
/// pushed work is retained, the next poll offers the task again from that pushed commit.
/// Nobody retries it.
#[tokio::test]
async fn a_silence_stopped_attempt_is_offered_again_from_its_last_pushed_commit() {
    use super::handoff::{self, Completion};
    use aq_admission::transport::ProcessOutcome;
    use aq_observation_admission::{Operation, Request, VERSION};
    use aq_server::{
        observations::transport,
        profiled_execution::stopped_settlement,
        stall::{policy::ExecutionPolicy, runtime::Sweep},
    };

    let (mut f, first) = pushed_result_fixture().await;
    let grant = handoff::granted(&mut f.case, &first).await;
    let start = handoff::start(&f.case, &grant).await;
    let state = f.case.env.env.state.clone();
    let pool = f.case.env.env.pool.clone();
    let (node, boot) = (f.case.env.env.node, f.case.request.identity.boot_id);
    let lineage = f.case.env.lineage.clone();
    let task = lineage.task_id;
    let predecessor = first.offered.lifecycle_binding.attempt_id;

    // The worker is in contact and relays the attempt's observations, and nothing has come
    // from the attempt since it started.
    let prepare = Request {
        version: VERSION,
        operation_id: Uuid::new_v4(),
        node_id: node,
        operation: Operation::Prepare {
            boot_id: boot,
            store_id: Uuid::new_v4(),
        },
    };
    let prepared = transport::mutate(&state, node, &prepare).await.unwrap();
    let activate = Request {
        operation_id: Uuid::new_v4(),
        operation: Operation::Activate {
            marker: prepared.current_owner.marker,
        },
        ..prepare
    };
    transport::mutate(&state, node, &activate).await.unwrap();
    let policy = ExecutionPolicy {
        silence_bound_ms: 1,
        ..ExecutionPolicy::v1()
    };
    // The case clock is fixed at the grant: move it past the silence limit.
    let at = (state.clock)().timestamp_millis() + policy.silence_bound_ms as i64;
    f.case.env.env.state.clock =
        Arc::new(move || chrono::DateTime::from_timestamp_millis(at).unwrap());
    let state = f.case.env.env.state.clone();
    let now = at as u64;
    sqlx::query(
        "UPDATE nodes SET last_seen_at=to_timestamp($2::double precision/1000) WHERE id=$1",
    )
    .bind(node)
    .bind(at)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(policy.replacement_ceiling, 1);
    for _ in 0..2 {
        Sweep::default().tick(&state, &policy, now).await.unwrap();
    }
    let (stop, rung, quarantines, spent): (String, String, i64, i32) = sqlx::query_as(
        "SELECT c.reason,e.rung,(SELECT count(*) FROM stall_quarantines),b.replacements
         FROM profiled_cancellations c JOIN stall_episodes e USING(attempt_id)
         JOIN stall_lineage_budgets b USING(lineage_id) WHERE c.attempt_id=$1",
    )
    .bind(predecessor)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (stop.as_str(), rung.as_str(), quarantines, spent),
        ("harness_silence", "replaced", 0, 1)
    );
    assert!(
        aq_machine_control::holds::current(&pool, lineage.project_id, task)
            .await
            .unwrap()
            .is_none(),
        "a silence stop below the ceiling holds nothing"
    );

    // The worker stops the harness, reports what it pushed, and frees the slot.
    handoff::record_result_after_start(
        &f.case,
        &start,
        MERGE,
        Completion::Pushed(ProcessOutcome::Cancelled),
    )
    .await;
    let report = super::node_slots::machine_report(node, boot, now, []);
    aq_swarm::machine::record(&pool, node, &report, now)
        .await
        .unwrap();
    stopped_settlement::Sweep::default()
        .tick(&state)
        .await
        .unwrap();

    // This fixture's attempts have no phase proposal, so a stop never proves slot 1's compute
    // free here (as in `node_slots::stopped_settlement`): the task is polled from a second slot.
    super::node_slots::register(&f.case, 2, None).await;
    let mut why = aq_server::test_support::scheduling_decisions(&mut f.case.env.env.state);
    let mut offers = Vec::new();
    // A poll that does not wait out the offer's assembly is answered by the next one.
    for _ in 0..3 {
        offers = super::node_slots::poll_slot(&f.case, 2).await;
        if !offers.is_empty() {
            break;
        }
        crate::common::native_offer::assembled_in_slot(&f.case, 2).await;
    }
    assert_eq!(offers.len(), 1, "not offered again: {:?}", why());
    let second = offers.remove(0);
    let successor = &second.offered.offer.binding;
    assert_ne!(successor.attempt_id, predecessor);
    assert_eq!(
        successor.assignment_generation,
        first.offered.offer.binding.assignment_generation + 1
    );
    let (base, lease, update_from_main) = f.grant(&second).await;
    assert_eq!(base, OLD);
    assert!(!update_from_main);
    assert_eq!(
        lease.as_deref(),
        Some(MERGE),
        "the replacement starts at the stopped attempt's last pushed commit"
    );
    let mut conn = pool.acquire().await.unwrap();
    let overrides = aq_machine_control::holds::overrides(&mut conn, task)
        .await
        .unwrap();
    assert!(overrides.is_empty(), "nobody retried it");
}

#[tokio::test]
async fn result_ready_is_not_repeated_after_attempt_authority_ends() {
    use aq_server::{
        playbooks::{
            domain::digest,
            host_adapters::GatewayGraph,
            review_domain::CatalogProfile,
            service::{Namespace, Service},
        },
        profiled_execution::{cancellation, settlement},
        protected_storage::{KeyFile, Keyring, ProtectionConfig},
    };
    use std::{os::unix::fs::PermissionsExt, sync::atomic::AtomicI64};

    for authority_end in ["cancelled", "revoked", "node_revoked"] {
        let (mut f, first) = pushed_result_fixture().await;
        let result = super::handoff::failed_with_push(&mut f.case, &first, MERGE).await;
        let pool = &f.case.env.env.pool;
        let mut state = f.case.env.env.state.clone();
        let clock = Arc::new(AtomicI64::new((state.clock)().timestamp_millis()));
        let at = clock.clone();
        state.clock = Arc::new(move || {
            chrono::DateTime::from_timestamp_millis(at.load(Ordering::SeqCst)).unwrap()
        });
        let lineage = &f.case.env.lineage;
        let namespace = Namespace {
            namespace_id: Uuid::new_v4(),
            generation: 1,
            name: "delivery-test".into(),
            workspace_id: lineage.workspace_id,
            project_id: lineage.project_id,
            owner_user_id: f.case.env.actor,
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("key");
        std::fs::write(&path, [9u8; 32]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let keys = Keyring::load(&ProtectionConfig {
            active_key_id: "test".into(),
            keys: vec![KeyFile {
                id: "test".into(),
                file: path,
            }],
        })
        .unwrap();
        let graph = Arc::new(GatewayGraph(state.agent_access.clone().unwrap()));
        let service = Service::new_host2(
            &state,
            namespace,
            Arc::new(keys),
            CatalogProfile::Host10,
            graph,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        service.initialize(f.case.env.actor).await.unwrap();
        let runtime = service.adopt_runtime(Uuid::new_v4(), 0).await.unwrap();
        sqlx::query("INSERT INTO playbook_engine_bindings(namespace_id,generation,binding,artifact,at_ms) VALUES($1,1,'aq.delivery','sha256:delivery-1',1)")
            .bind(service.namespace.namespace_id).execute(pool).await.unwrap();
        assert_eq!(service.collect_result_ready(&runtime, 8).await.unwrap(), 1);
        let page = service.outbox(&runtime, 0, 8).await.unwrap();
        let [(_, id, event)] = page.as_slice() else {
            panic!("expected one event")
        };
        assert_eq!(event.contract.name, "aq.work.result_ready");
        assert_eq!(event.payload["result_id"], json!(result));
        service
            .acknowledge_event(
                &runtime,
                *id,
                aq_playbook_host::runner::EventDisposition {
                    key: digest(&(&event.producer, 0_u64, &event.event_id)).unwrap(),
                    duplicate: false,
                    destinations: 0,
                },
                true,
            )
            .await
            .unwrap();

        let binding = &first.offered.offer.binding;
        if authority_end == "node_revoked" {
            assert!(
                state
                    .store
                    .revoke_node(f.case.request.identity.node_id, (state.clock)())
                    .await
                    .unwrap()
            );
        } else if authority_end == "revoked" {
            sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(state,'{revoked}','true') WHERE attempt_id=$1")
                .bind(binding.attempt_id).execute(pool).await.unwrap();
        } else {
            cancellation::cancel(
                &state,
                binding.attempt_id,
                Uuid::new_v4(),
                "harness_silence",
            )
            .await
            .unwrap();
        }
        assert_eq!(
            Box::pin(settlement::return_by_playbook(&state, result, "policy"))
                .await
                .unwrap(),
            aq_playbook_domain::delivery_decisions::Settled::Stale
        );
        let (limits, _) = aq_role_settings::delivery_limits(pool).await.unwrap();
        for _ in 0..3 {
            clock.fetch_add(limits.decision_repeat_ms as i64 + 1, Ordering::SeqCst);
            assert_eq!(service.collect_result_ready(&runtime, 8).await.unwrap(), 0);
        }
        assert!(service.outbox(&runtime, 0, 8).await.unwrap().is_empty());
    }
}

/// Siblings exported from the same main; one published first and the other's
/// fast-forward was rejected. Git/host replies and the unpublished settlement
/// are synthetic; result recording, supervisor retry and recovery admission run
/// through their real owners with a retained checkpoint and immutable patch.
#[tokio::test]
async fn unpublished_fast_forward_sibling_race_can_retry_fresh_without_recreating_task() {
    Box::pin(retained_binding_recovery(Retained::Resumed)).await;
}

#[tokio::test]
async fn conflicting_retained_binding_skips_task_and_offers_other_work_in_the_slot() {
    Box::pin(retained_binding_recovery(Retained::Conflicting)).await;
}

/// Task 6dec3963 (live: review-marketplace 1e2a777c after central aq-git was replaced):
/// the exhausted integration's task ref is deleted after its checkpoint was retained. A
/// reasoned retry recreates it at the exact retained commit and the replacement resumes there.
#[tokio::test]
async fn retained_retry_recreates_a_lost_task_ref_from_its_retained_checkpoint() {
    Box::pin(retained_binding_recovery(Retained::RefLost {
        artifact: true,
    }))
    .await;
}

/// Task 6dec3963: neither the task ref nor the retained checkpoint survived. The refusal says
/// so, and a fresh retry is accepted as an unrecoverable handoff with its own receipt.
#[tokio::test]
async fn retained_retry_with_lost_ref_and_artifact_accepts_a_fresh_start() {
    Box::pin(retained_binding_recovery(Retained::RefLost {
        artifact: false,
    }))
    .await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Retained {
    /// The exhausted integration resumes its saved task head.
    Resumed,
    /// A conflicting earlier binding survives the fresh start.
    Conflicting,
    /// Central aq-git lost the exhausted integration's task ref (and, without `artifact`,
    /// the retained checkpoint too).
    RefLost { artifact: bool },
}

async fn retained_binding_recovery(mode: Retained) {
    let conflicting = mode == Retained::Conflicting;
    use aq_machine_control::fresh::UNPUBLISHED_HOLD;
    use aq_server::profiled_execution::replacement::{self, Assessment};
    let mut f = Fixture::new(true, true).await;
    super::node_slots::register(&f.case, 2, None).await;
    let mut config = (*f.case.env.env.state.config).clone();
    config.delivery.as_mut().unwrap().task_allowlist = None;
    f.case.env.env.state.config = Arc::new(config);
    let pool = f.case.env.env.pool.clone();
    // Recovery carries the original evidence as well as the ordinary startup.
    crate::common::roles::save(
        &pool,
        f.case.env.actor,
        aq_profiles::roles::Kind::Execution,
        "sandbox",
        &crate::common::roles::execution(32768),
    )
    .await;
    let project = f.case.env.lineage.project_id;
    sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{publication}',$2) WHERE project_id=$1")
        .bind(project)
        .bind(json!({"mode":"fast_forward","target":"refs/heads/main"}))
        .execute(&pool).await.unwrap();
    let first = super::node_slots::offered(&f.case, 1).await;
    let sibling = if conflicting {
        None // Leave other ready work available to the refused slot.
    } else {
        Some(super::node_slots::offered(&f.case, 2).await)
    };
    let task = f.case.env.lineage.task_id;
    let predecessor = first.offered.lifecycle_binding.attempt_id;
    assert_eq!(first.offered.lifecycle_binding.task_id, task);
    if let Some(sibling) = &sibling {
        assert_eq!(
            sibling.offered.lifecycle_binding.task_id,
            f.case.second_task
        );
    }
    for offer in std::iter::once(&first).chain(sibling.iter()) {
        assert_eq!(f.granted_base(offer).await.as_deref(), Some(OLD));
    }
    let context_url = format!(
        "{}/v1/workspaces/{}/nodes/{task}/context",
        f.case.graph_url, f.case.env.lineage.workspace_id
    );
    let before: Value = reqwest::get(&context_url)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let report = super::handoff::unpublished(&mut f.case, &first, MERGE).await;
    let original: Vec<u8> =
        sqlx::query_scalar("SELECT report_bytes FROM profiled_result_reports WHERE report_id=$1")
            .bind(report)
            .fetch_one(&pool)
            .await
            .unwrap();
    let original_source: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('manifest',manifest,'receipt',receipt,'central_receipt',central_receipt) FROM source_transfers WHERE attempt_id=$1",
    ).bind(predecessor).fetch_one(&pool).await.unwrap();
    // The sibling won publication. Leave main's *fresh* cache on OLD: retry
    // must fetch NEW even though the ordinary cache freshness window has not elapsed.
    *f.remote.lock().unwrap() = NEW;
    let now = (f.case.env.env.state.clock)().timestamp_millis();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL aq.settlement_owner='aq.settlement-owner.auto.1'")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_auto_settlements(report_id,attempt_id,policy_actor,disposition,reason,evidence,created_at_ms,updated_at_ms) VALUES($1,$2,'aq.settlement.default-policy@1','rework_required','delivery_unpublished',$3,$4,$4)")
        .bind(report).bind(predecessor)
        .bind(json!({"delivery":{"state":"unpublished","reason":"target_moved","observed_target":NEW},"sibling_task":f.case.second_task}))
        .bind(now).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        replacement::assess_task(&f.case.env.env.state, task, now as u64)
            .await
            .unwrap(),
        Assessment::Blocked(UNPUBLISHED_HOLD)
    );
    let (status, refused) = super::holds::retry_with(&f.case, Uuid::new_v4(), None, false).await;
    assert_eq!(status, 422, "{refused}");
    assert!(refused["message"].as_str().unwrap().contains("fresh=true"));
    let operation = Uuid::new_v4();
    let token =
        crate::common::supervisor::supervisor_token(&f.case.env.env.state, &pool, Some(project))
            .await;
    let request = json!({"operation_id":operation,"reason":"sibling landed first",
        "params":{"project_id":project,"task_id":task,"expected_version":"1","fresh":true}});
    for _ in 0..2 {
        let receipt =
            super::holds::supervisor_command(&f.case, &token, "task.retry", &request).await;
        assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
    }
    let records: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT released_attempt_id,hold_code,reason FROM task_fresh_starts WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        records,
        vec![(
            predecessor,
            UNPUBLISHED_HOLD.into(),
            "sibling landed first".into()
        )]
    );
    assert_eq!(
        replacement::assess_task(&f.case.env.env.state, task, now as u64)
            .await
            .unwrap(),
        Assessment::Fresh
    );
    let comments = super::holds::system_comments(&f.case, task).await;
    assert_eq!(
        comments
            .iter()
            .filter(|(_, body)| body.contains(UNPUBLISHED_HOLD)
                && body.contains("started this task fresh"))
            .count(),
        1
    );
    let after: Value = reqwest::get(&context_url)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        after, before,
        "task identity, content and all dependency edges stay"
    );
    if conflicting {
        // A previous binding survives while the task is eligible for a fresh
        // admission, as in the production failure. It must never be overwritten.
        sqlx::query("INSERT INTO retained_local_integration_attempts(operation_id,attempt_id) VALUES($1,$2)")
            .bind(operation).bind(predecessor).execute(&pool).await.unwrap();
        // A sequence survives rollback and proves publication reached the
        // conflicting insert before moving on to the sibling.
        sqlx::raw_sql(
            "CREATE SEQUENCE retained_binding_insert_calls;
             CREATE FUNCTION observe_retained_binding() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
               PERFORM nextval('retained_binding_insert_calls');
               RETURN NEW;
             END $$;
             CREATE TRIGGER observe_retained_binding BEFORE INSERT
             ON retained_local_integration_attempts FOR EACH ROW
             EXECUTE FUNCTION observe_retained_binding();",
        )
        .execute(&pool)
        .await
        .unwrap();
        let other = f.offer().await;
        assert_eq!(other.offered.lifecycle_binding.task_id, f.case.second_task);
        let reached_insert: bool =
            sqlx::query_scalar("SELECT is_called FROM retained_binding_insert_calls")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            reached_insert,
            "publication must encounter the conflicting identity"
        );
        assembled(&f.case).await;
        assert!(aq_machine_control::offer_assembly::current(project, task).is_none());
        let attempts: i64 =
            sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
                .bind(task)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(attempts, 1, "refused candidate attempt must roll back");
        let saved: Uuid = sqlx::query_scalar(
            "SELECT attempt_id FROM retained_local_integration_attempts WHERE operation_id=$1",
        )
        .bind(operation)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(saved, predecessor);
        f.task_heads
            .lock()
            .unwrap()
            .insert(format!("refs/heads/aq/{task}"), MERGE.into());
        let retention = f.case.env.env.state.source_retention.take();
        let refused = super::holds::supervisor_command(
            &f.case,
            &token,
            "task.retry",
            &json!({
                "operation_id":Uuid::new_v4(),"reason":"Retry needs the saved task ref",
                "params":{"project_id":project,"task_id":task,"expected_version":"1"}
            }),
        )
        .await;
        assert_eq!(refused["data"]["disposition"], "rejected", "{refused}");
        assert_eq!(
            refused["data"]["reason"], "retained_integration_task_ref_unavailable",
            "{refused}"
        );
        let overrides: i64 =
            sqlx::query_scalar("SELECT count(*) FROM task_limit_overrides WHERE task_id=$1")
                .bind(task)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(overrides, 0, "refusal changes no retry budget");
        f.case.env.env.state.source_retention = retention;
        // No current started attempt remains after the fresh-start boundary.
        // The retained release proof still permits one owner-authorized offer.
        let retry = Uuid::new_v4();
        let request = json!({"operation_id":retry,"reason":"Resume the retained task head after failed admission",
            "params":{"project_id":project,"task_id":task,"expected_version":"1"}});
        for _ in 0..2 {
            let receipt =
                super::holds::supervisor_command(&f.case, &token, "task.retry", &request).await;
            assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
            assert!(
                receipt.to_string().contains("replacement_release"),
                "{receipt}"
            );
        }
        let resumed = super::node_slots::offered(&f.case, 2).await;
        assert_eq!(resumed.offered.lifecycle_binding.task_id, task);
        let (_, lease, _) = f.grant(&resumed).await;
        assert_eq!(lease.as_deref(), Some(MERGE));
        let text = super::launches::startup_text(&f.case, &resumed).await;
        assert!(text.contains("resumes from the retained task branch head"));
        let consumed: Vec<Uuid> = sqlx::query_scalar("SELECT attempt_id FROM retained_local_integration_retry_attempts WHERE operation_id=$1")
            .bind(retry).fetch_all(&pool).await.unwrap();
        assert_eq!(consumed, vec![resumed.offered.lifecycle_binding.attempt_id]);
        let after: Value = reqwest::get(&context_url)
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(after["node"]["version"], 2);
        let comments = super::holds::system_comments(&f.case, task).await;
        assert_eq!(
            comments
                .iter()
                .filter(|(_, body)| body
                    .contains("Resume the retained task head after failed admission"))
                .count(),
            1
        );
        return;
    }
    // Reproduce an already-recorded binding at the insert seam. The duplicate
    // must be accepted without UPDATE (the production table is immutable).
    sqlx::raw_sql(
        "CREATE FUNCTION replay_retained_binding() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF pg_trigger_depth() = 1 THEN
             INSERT INTO retained_local_integration_attempts(operation_id,attempt_id)
             VALUES(NEW.operation_id,NEW.attempt_id);
           END IF;
           RETURN NEW;
         END $$;
         CREATE TRIGGER replay_retained_binding BEFORE INSERT
         ON retained_local_integration_attempts FOR EACH ROW
         EXECUTE FUNCTION replay_retained_binding();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let next = f.offer().await;
    assert_eq!(next.offered.lifecycle_binding.task_id, task);
    assert_ne!(next.offered.lifecycle_binding.attempt_id, predecessor);
    assert_eq!(f.granted_base(&next).await.as_deref(), Some(NEW));
    let plan: aq_delivery::local_integration::Plan = serde_json::from_value(
        sqlx::query_scalar::<_, Value>(
            "SELECT plan FROM retained_local_integrations WHERE operation_id=$1",
        )
        .bind(operation)
        .fetch_one(&pool)
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(plan.validate());
    assert_eq!(plan.report, report);
    assert_eq!(plan.predecessor, predecessor);
    assert_eq!(plan.source_base, OLD);
    assert_eq!(plan.source_head, MERGE);
    assert_eq!(
        plan.original_content,
        aq_profiled_state::task_content::of(
            &task.to_string(),
            &before["node"],
            before["edges"].as_array().unwrap(),
        )
        .unwrap()
    );
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&plan.patch_base64)
            .unwrap(),
        PATCH
    );
    let payload = super::launches::startup_text(&f.case, &next).await;
    next.startup.verify_payload(payload.as_bytes()).unwrap();
    assert!(payload.contains(&serde_json::to_string(&plan).unwrap()));
    let attempts: Vec<Uuid> = sqlx::query_scalar(
        "SELECT attempt_id FROM retained_local_integration_attempts WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(attempts, vec![next.offered.lifecycle_binding.attempt_id]);
    let unchanged: Vec<u8> =
        sqlx::query_scalar("SELECT report_bytes FROM profiled_result_reports WHERE report_id=$1")
            .bind(report)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(unchanged, original);
    let unchanged_source: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('manifest',manifest,'receipt',receipt,'central_receipt',central_receipt) FROM source_transfers WHERE import_operation_id=$1",
    ).bind(plan.source_operation).fetch_one(&pool).await.unwrap();
    assert_eq!(unchanged_source, original_source);
    let bases: Vec<String> = sqlx::query_scalar("SELECT e.request_bytes FROM profiled_launch_source_exports l JOIN profiled_source_exports e USING(operation_id) WHERE l.attempt_id=ANY($1)")
        .bind(vec![predecessor, next.offered.lifecycle_binding.attempt_id])
        .fetch_all(&pool).await.unwrap().into_iter().map(|bytes: Vec<u8>| {
            let request: Value = serde_json::from_slice(&bytes).unwrap();
            request["base"]["hex"].as_str().unwrap().to_owned()
        }).collect();
    assert_eq!(
        bases.len(),
        2,
        "old history/export remains alongside new source"
    );
    assert!(bases.contains(&OLD.to_owned()) && bases.contains(&NEW.to_owned()));

    // Regression: a finished integration used its one automatic attempt. A
    // reasoned owner retry must resume its saved task head, once, rather than
    // confirm an empty receipt or silently start over on main.
    let integration_attempt = next.offered.lifecycle_binding.attempt_id;
    let integration_report = super::handoff::unpublished(&mut f.case, &next, SECOND_MERGE).await;
    let now = (f.case.env.env.state.clock)().timestamp_millis();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL aq.settlement_owner='aq.settlement-owner.auto.1'")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_auto_settlements(report_id,attempt_id,policy_actor,disposition,reason,evidence,created_at_ms,updated_at_ms) VALUES($1,$2,'aq.settlement.default-policy@1','rework_required','delivery_unpublished','{}',$3,$3)")
        .bind(integration_report).bind(integration_attempt).bind(now).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    f.task_heads
        .lock()
        .unwrap()
        .insert(format!("refs/heads/aq/{task}"), SECOND_MERGE.into());
    // Production can reach this hold after the integration already released
    // its claim. Keep the real stop and immutable release evidence.
    let Assessment::Replace(stopped) =
        replacement::fresh_predecessor(&f.case.env.env.state, task, now as u64)
            .await
            .unwrap()
    else {
        panic!("stopped integration must have complete replacement proof");
    };
    let mut tx = pool.begin().await.unwrap();
    aq_profiled_state::replacement_sql::lock_release(&mut tx, task, integration_attempt)
        .await
        .unwrap();
    aq_profiled_state::replacement_sql::record_release(&mut tx, task, &stopped, now as u64)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        replacement::assess_task(&f.case.env.env.state, task, now as u64)
            .await
            .unwrap()
            .blocked(),
        Some("retained_integration_attempt_exhausted")
    );
    let (status, refused) = super::holds::retry_with(&f.case, Uuid::new_v4(), None, false).await;
    assert_eq!(status, 422, "{refused}");
    assert_eq!(
        refused["error"]["code"]
            .as_str()
            .or_else(|| refused["code"].as_str()),
        Some("retained_integration_attempt_exhausted"),
        "{refused}"
    );
    if let Retained::RefLost { artifact } = mode {
        return Box::pin(lost_task_ref(&f, &token, integration_attempt, artifact)).await;
    }
    let retry_operation = Uuid::new_v4();
    let retry_request = json!({"operation_id":retry_operation,"reason":"Resume retained integration after internal error",
        "params":{"project_id":project,"task_id":task,"expected_version":"1"}});
    for _ in 0..2 {
        let receipt =
            super::holds::supervisor_command(&f.case, &token, "task.retry", &retry_request).await;
        assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
        assert!(
            receipt.to_string().contains("replacement_release"),
            "{receipt}"
        );
    }
    let overrides: i64 = sqlx::query_scalar("SELECT count(*) FROM task_limit_overrides WHERE operation_id=$1 AND attempt_id=$2 AND hold_code='retained_integration_attempt_exhausted'")
        .bind(retry_operation).bind(integration_attempt).fetch_one(&pool).await.unwrap();
    assert_eq!(overrides, 1);
    let comments = super::holds::system_comments(&f.case, task).await;
    assert_eq!(
        comments
            .iter()
            .filter(
                |(_, body)| body.contains("retained_integration_attempt_exhausted")
                    && body.contains("Resume retained integration")
            )
            .count(),
        1
    );
    let current: Value = reqwest::get(&context_url)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(current["node"]["version"], 2, "{current}");
    let resumed = f.offer().await;
    assert_eq!(resumed.offered.lifecycle_binding.task_id, task);
    let (base, lease, _) = f.grant(&resumed).await;
    assert_eq!(
        base, NEW,
        "the retained admission keeps its original main base"
    );
    assert_eq!(
        lease.as_deref(),
        Some(SECOND_MERGE),
        "the checkout resumes the saved task head"
    );
    let payload = super::launches::startup_text(&f.case, &resumed).await;
    assert!(payload.contains("resumes from the retained task branch head"));
    let consumed: (Uuid, Uuid, Uuid) = sqlx::query_as("SELECT integration_operation,predecessor,attempt_id FROM retained_local_integration_retry_attempts WHERE operation_id=$1")
        .bind(retry_operation).fetch_one(&pool).await.unwrap();
    assert_eq!(
        consumed,
        (
            operation,
            integration_attempt,
            resumed.offered.lifecycle_binding.attempt_id
        )
    );
    let original_binding: Uuid = sqlx::query_scalar(
        "SELECT attempt_id FROM retained_local_integration_attempts WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(original_binding, integration_attempt);
    let starts =
        aq_human_work::history::starts(&pool, &[resumed.offered.lifecycle_binding.attempt_id])
            .await
            .unwrap();
    assert_eq!(
        starts[&resumed.offered.lifecycle_binding.attempt_id].view()["mechanism"],
        "task_retry"
    );
    assert_eq!(
        starts[&resumed.offered.lifecycle_binding.attempt_id].view()["predecessor_attempt_id"],
        json!(integration_attempt)
    );

    let resumed_report = super::handoff::unpublished(&mut f.case, &resumed, SECOND_MERGE).await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL aq.settlement_owner='aq.settlement-owner.auto.1'")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_auto_settlements(report_id,attempt_id,policy_actor,disposition,reason,evidence,created_at_ms,updated_at_ms) VALUES($1,$2,'aq.settlement.default-policy@1','rework_required','delivery_unpublished','{}',$3,$3)")
        .bind(resumed_report).bind(resumed.offered.lifecycle_binding.attempt_id).bind(now).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let replay =
        super::holds::supervisor_command(&f.case, &token, "task.retry", &retry_request).await;
    assert_eq!(replay["data"]["disposition"], "confirmed", "{replay}");
    assert_eq!(
        replacement::assess_task(&f.case.env.env.state, task, now as u64)
            .await
            .unwrap()
            .blocked(),
        Some("retained_integration_attempt_exhausted"),
        "one owner operation authorizes only one replacement"
    );
}

/// One receive-pack central Git's HTTP socket received: its grant headers and its one command.
#[derive(Debug, Clone)]
struct ReceivedPush {
    base: String,
    task_ref: String,
    attempt: Option<String>,
    command: String,
}

/// A git-HTTP socket at `path` that applies a receive-pack creating an absent task ref to the
/// fixture's central refs (`heads`), as Git's own old-value check would, and records it.
fn central_git_http(
    path: &std::path::Path,
    heads: Arc<Mutex<BTreeMap<String, String>>>,
) -> (Arc<Mutex<Vec<ReceivedPush>>>, JoinHandle<()>) {
    let received = Arc::new(Mutex::new(Vec::new()));
    let seen = received.clone();
    let receive = axum::routing::post(
        move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
            let header = |name: &str| {
                headers
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            };
            let length =
                usize::from_str_radix(std::str::from_utf8(&body[..4]).unwrap(), 16).unwrap();
            let line = std::str::from_utf8(&body[4..length]).unwrap();
            let command = line.split('\0').next().unwrap().to_owned();
            let [old, new, reference] = command.split(' ').collect::<Vec<_>>()[..] else {
                panic!("{command}")
            };
            let mut heads = heads.lock().unwrap();
            let applied = old == "0".repeat(40) && !heads.contains_key(reference);
            if applied {
                heads.insert(reference.to_owned(), new.to_owned());
            }
            seen.lock().unwrap().push(ReceivedPush {
                base: header("aq-base").unwrap(),
                task_ref: header("aq-task-ref").unwrap(),
                attempt: header("aq-attempt"),
                command: command.clone(),
            });
            let status = if applied { "ok" } else { "ng" };
            std::future::ready(format!("unpack ok\n{status} {reference}\n"))
        },
    );
    let app = axum::Router::new().route("/{repository}/git-receive-pack", receive);
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (received, task)
}

async fn lost_task_ref(f: &Fixture, token: &str, integration: Uuid, artifact: bool) {
    use aq_server::profiled_execution::replacement::{self, Assessment};
    let pool = &f.case.env.env.pool;
    let (project, task) = (f.case.env.lineage.project_id, f.case.env.lineage.task_id);
    let repository = f.case.env.frozen.project.binding.repository_id;
    let reference = format!("refs/heads/aq/{task}");
    let (transfer, import, handle, manifest, central): (Uuid, Uuid, Uuid, Value, Value) =
        sqlx::query_as("SELECT transfer_id,import_operation_id,artifact_id,manifest,central_receipt FROM source_transfers WHERE attempt_id=$1 AND state='retained'")
            .bind(integration).fetch_one(pool).await.unwrap();
    assert_eq!(manifest["checkpoint"]["hex"], SECOND_MERGE);
    // The integration's retained checkpoint was on the task ref; central aq-git lost the ref.
    assert_eq!(
        f.task_heads.lock().unwrap().remove(&reference).as_deref(),
        Some(SECOND_MERGE)
    );
    {
        let mut records = f.central_records.lock().unwrap();
        if artifact {
            let mut payload = json!({"operation":"artifact.import","repository_id":repository,
                "expected_binding_generation":1,"params":{"artifact_handle":handle}});
            payload.sort_all_objects();
            use sha2::Digest;
            let hash = hex::encode(sha2::Sha256::digest(serde_json::to_vec(&payload).unwrap()));
            records.insert(
                import.to_string(),
                json!({"version":1,"id":import,"status":"complete",
                "phase":"complete","generation":2,"error":null,"payload":payload,"payload_hash":hash,
                "metadata":{"transfer_id":handle,"manifest_digest":central["manifest_digest"]},
                "result":central}),
            );
            records.insert(
                handle.to_string(),
                json!({"version":1,"id":handle,"repository_id":repository,
                "binding_generation":1,"generation":1,"state":"active","resource":"transfer",
                "refs":[{"name":format!("refs/aq-git/transfers/{handle}"),"oid":SECOND_MERGE}],
                "release_operation":null,"release_reason":null}),
            );
        } else {
            // A replaced aq-git has neither the import journal nor the retention.
            let missing = |code: &str| json!({"error":{"code":code,"message":"not found","details":{},"retry":"never"}});
            records.insert(import.to_string(), missing("operation_not_found"));
            records.insert(handle.to_string(), missing("retention_not_found"));
        }
    }
    let retry = |operation: Uuid, fresh: bool| {
        json!({"operation_id":operation,"reason":"Central aq-git lost the retained task ref",
            "params":{"project_id":project,"task_id":task,"expected_version":"1","fresh":fresh}})
    };
    let overrides = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM task_limit_overrides WHERE task_id=$1 AND attempt_id=$2",
        )
        .bind(task)
        .bind(integration)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    // No git-HTTP socket answers yet: the artifact is verified but the ref cannot be made.
    let refused = super::holds::supervisor_command(
        &f.case,
        token,
        "task.retry",
        &retry(Uuid::new_v4(), false),
    )
    .await;
    assert_eq!(refused["data"]["disposition"], "rejected", "{refused}");
    let (code, kind) = if artifact {
        (
            "retained_integration_task_ref_unavailable",
            "retained_source_recoverable",
        )
    } else {
        (
            "retained_integration_task_ref_unrecoverable",
            "retained_source_unrecoverable",
        )
    };
    assert_eq!(refused["data"]["reason"], code, "{refused}");
    assert_eq!(
        refused["data"]["blocking_refs"],
        json!([{"type":kind,"id":transfer.to_string()}]),
        "{refused}"
    );
    assert_eq!(refused["data"]["settle_command"], "task.retry", "{refused}");
    assert_eq!(overrides().await, 0, "a refusal changes no retry budget");
    let http = f
        .case
        .env
        .env
        .state
        .config
        .delivery
        .as_ref()
        .unwrap()
        .git_http_socket
        .clone()
        .unwrap();
    let (pushes, _http) = central_git_http(&http, f.task_heads.clone());
    let now = (f.case.env.env.state.clock)().timestamp_millis() as u64;
    if artifact {
        let operation = Uuid::new_v4();
        for _ in 0..2 {
            let receipt = super::holds::supervisor_command(
                &f.case,
                token,
                "task.retry",
                &retry(operation, false),
            )
            .await;
            assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
            assert!(
                receipt.to_string().contains("replacement_release"),
                "{receipt}"
            );
        }
        let pushes = pushes.lock().unwrap().clone();
        assert_eq!(pushes.len(), 1, "{pushes:?}");
        assert_eq!(
            pushes[0].command,
            format!("{} {SECOND_MERGE} {reference}", "0".repeat(40))
        );
        assert_eq!(pushes[0].task_ref, reference);
        assert_eq!(
            pushes[0].base,
            manifest["source"]["base"]["hex"].as_str().unwrap()
        );
        assert_eq!(
            pushes[0].attempt, None,
            "a plain push under the attempt's grant range"
        );
        assert_eq!(
            f.task_heads
                .lock()
                .unwrap()
                .get(&reference)
                .map(String::as_str),
            Some(SECOND_MERGE)
        );
        assert_eq!(overrides().await, 1);
        let resumed = f.offer().await;
        assert_eq!(resumed.offered.lifecycle_binding.task_id, task);
        let (_, lease, _) = f.grant(&resumed).await;
        assert_eq!(
            lease.as_deref(),
            Some(SECOND_MERGE),
            "the replacement starts from the restored retained commit"
        );
        let payload = super::launches::startup_text(&f.case, &resumed).await;
        assert!(payload.contains("resumes from the retained task branch head"));
        let consumed: Uuid = sqlx::query_scalar("SELECT attempt_id FROM retained_local_integration_retry_attempts WHERE operation_id=$1")
            .bind(operation).fetch_one(pool).await.unwrap();
        assert_eq!(consumed, resumed.offered.lifecycle_binding.attempt_id);
        return;
    }
    // The task ref stays absent and the artifact unrecoverable: a fresh retry moves the task.
    let operation = Uuid::new_v4();
    for _ in 0..2 {
        let receipt =
            super::holds::supervisor_command(&f.case, token, "task.retry", &retry(operation, true))
                .await;
        assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
        assert!(
            receipt["data"]["receipt_refs"]
                .as_array()
                .unwrap()
                .contains(&json!({"type":"unrecoverable_handoff","id":integration.to_string()})),
            "{receipt}"
        );
    }
    assert!(pushes.lock().unwrap().is_empty(), "nothing is pushed");
    let started: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT released_attempt_id,hold_code FROM task_fresh_starts WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        started,
        vec![(
            integration,
            aq_machine_control::fresh::RETAINED_SOURCE_UNRECOVERABLE.into()
        )]
    );
    assert_eq!(overrides().await, 0, "a fresh start overrides no budget");
    assert_eq!(
        replacement::assess_task(&f.case.env.env.state, task, now)
            .await
            .unwrap(),
        Assessment::Fresh
    );
    let comments = super::holds::system_comments(&f.case, task).await;
    assert_eq!(
        comments
            .iter()
            .filter(|(_, body)| body.contains("started this task fresh")
                && body.contains(aq_machine_control::fresh::RETAINED_SOURCE_UNRECOVERABLE))
            .count(),
        1
    );
    let next = f.offer().await;
    assert_eq!(next.offered.lifecycle_binding.task_id, task);
    let (_, lease, _) = f.grant(&next).await;
    assert_eq!(lease, None, "no task ref is left to lease");
    let payload = super::launches::startup_text(&f.case, &next).await;
    assert!(!payload.contains("resumes from the retained task branch head"));
}

#[tokio::test]
async fn source_hold_recheck_names_a_bad_commit_then_recovers_the_followed_ref() {
    use aq_role_settings::refusals::{self, OfferRefusal, RefusedTask, SourceFailure};
    let f = Fixture::new(true, false).await;
    let (state, pool) = (&f.case.env.env.state, &f.case.env.env.pool);
    let task = f.case.env.lineage.task_id;
    let now = (state.clock)().timestamp_millis();
    refusals::record(
        pool,
        RefusedTask {
            task,
            project: f.case.env.lineage.project_id,
        },
        &OfferRefusal::SourceObservation {
            reason: SourceFailure::ExportUnavailable,
            claim_id: None,
            stage: None,
            git_operation_id: None,
            git_refusal: None,
            retained_source: None,
        },
        now - 30_000,
    )
    .await;
    f.retention_fault.store(3, Ordering::SeqCst);
    let mut sweep = agent_access::human::offer_waits::Sweep::default();
    sweep.tick(state).await.unwrap();
    let reason = refusals::shown(pool, task).await.unwrap();
    assert_eq!(reason["reason"], "commit_mismatch", "{reason}");
    assert_eq!(reason["recorded_at_ms"], now);
    f.retention_fault.store(0, Ordering::SeqCst);
    // Make the next check due without expiring the synthetic worker inventory.
    sqlx::query("UPDATE task_offer_refusals SET recorded_at_ms=$2 WHERE task_id=$1")
        .bind(task)
        .bind(now - 30_000)
        .execute(pool)
        .await
        .unwrap();
    sweep.tick(state).await.unwrap(); // wrap the cursor
    sweep.tick(state).await.unwrap();
    assert!(refusals::shown(pool, task).await.is_none());
    let offer = f.offer().await;
    assert_eq!(offer.offered.lifecycle_binding.task_id, task);
    assert_eq!(f.granted_base(&offer).await.as_deref(), Some(OLD));
}
