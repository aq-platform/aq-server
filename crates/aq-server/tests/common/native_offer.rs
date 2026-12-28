//! Synthetic qualified owners, actual public Graph/private Git I/O and SQL/router
//! assembly. No provider, real model or physical runtime qualification is claimed.
use super::selection::{self, SelectionFixture};
use aq_admission::{
    ArtifactKind, ArtifactRef, Digest,
    control::{ControlReply, decode_reply},
    transport::{Feature, Poll, Register, TransportDocument, WorkerIdentity},
};
use aq_server::{
    AppState,
    profiled_execution::{
        config::{ProfiledConfig, ProjectPolicy, QualifiedRuntime},
        definitions::Definition,
        policies,
    },
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use std::{collections::BTreeMap, path::Path, sync::Mutex};
use tower::ServiceExt;
use uuid::Uuid;
/// The commit the synthetic aq-git peer creates for every `candidate.create`.
pub const HANDOFF_CANDIDATE: &str = "6666666666666666666666666666666666666666";
pub const GIT_BUSY_AFTER_EXPORT: u8 = 19;
pub const EXPIRE_EXPORT_INSPECTION: u8 = 21;
pub const SLOW_FINAL_INSPECTION: u8 = 22;
pub const STALLED_FINAL_INSPECTION: u8 = 23;
pub const STALLED_INITIAL_INSPECTION: u8 = 24;
#[derive(Default)]
pub struct ExportJournal {
    pub deadlines: AtomicU8,
    pub fail_inspection_after: AtomicU8,
    pub inspection_deadline_ms: std::sync::atomic::AtomicU64,
    records: Mutex<BTreeMap<Uuid, ExportRecord>>,
}

struct ExportRecord {
    payload: Value,
    calls: usize,
    builds: usize,
    deadline_ms: u64,
    result: Option<Value>,
}

impl ExportJournal {
    pub fn counts(&self) -> (usize, usize, usize) {
        let records = self.records.lock().unwrap();
        (
            records.len(),
            records.values().map(|r| r.calls).sum(),
            records.values().map(|r| r.builds).sum(),
        )
    }

    fn begin(&self, id: Uuid, request: &Value) -> Option<Value> {
        let payload = json!({"operation":request["operation"],"repository_id":request["repository_id"],
            "expected_binding_generation":request["expected_binding_generation"],"params":request["params"]});
        let mut records = self.records.lock().unwrap();
        let record = records.entry(id).or_insert_with(|| ExportRecord {
            payload: payload.clone(),
            calls: 0,
            builds: 0,
            deadline_ms: request["deadline_ms"].as_u64().unwrap(),
            result: None,
        });
        record.calls += 1;
        if record.payload != payload {
            return Some(json!({"refused":{"code":"idempotency_conflict",
                "message":"operation ID already has another payload","details":{},"retry":"manual"}}));
        }
        record.result.clone()
    }

    pub fn deadline_ms(&self, id: Uuid) -> u64 {
        self.records.lock().unwrap()[&id].deadline_ms
    }

    pub fn show(&self, id: Uuid) -> Value {
        let records = self.records.lock().unwrap();
        let Some(r) = records.get(&id) else {
            return json!({"refused":{"code":"operation_not_found","message":"operation not found",
                "details":{},"retry":"manual"}});
        };
        let (status, generation) = if r.result.is_some() {
            ("complete", 2)
        } else {
            ("pending", 1)
        };
        json!({"version":1,"id":id,"status":status,"phase":"intent","generation":generation,
            "error":null,"payload":r.payload,"result":r.result})
    }

    fn complete(&self, id: Uuid, root: &Path, producer: Uuid, request: &Value) -> Value {
        let dir = root.join("artifacts").join(id.to_string());
        create_git_directory(&dir);
        let bundle = b"synthetic bytes, not a qualified Git bundle";
        let params = &request["params"];
        let manifest = json!({"format_version":1,"repository_id":request["repository_id"],
            "repository_identity":"synthetic-native-repository",
            "binding_generation":request["expected_binding_generation"],"transfer_id":id,
            "object_format":"sha1","base":params["base"],"source":params["source"],
            "prerequisites":[],"bundle_size":bundle.len(),"bundle_sha256":Digest::of(bundle),
            "producer_installation_id":producer,"reference_only":false,
            "caller_correlation":params["caller_correlation"]});
        write_git_file(dir.join("objects.bundle"), bundle);
        write_git_file(
            dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        );
        let result = json!({"artifact_handle":id,"retention_handle":id,"manifest":manifest});
        let mut records = self.records.lock().unwrap();
        let record = records.get_mut(&id).unwrap();
        record.builds += 1;
        record.result = Some(result.clone());
        result
    }
}

/// Graph's answer about a [`Case::dependents`] edge: the relationship pages of
/// either end and each dependent's readiness. `None` for any other request.
fn dependency_page(
    uri: &axum::http::Uri,
    (workspace, task): (Uuid, Uuid),
    dependents: &[Uuid],
    mode: u8,
) -> Option<Value> {
    if dependents.is_empty() {
        return None;
    }
    let path = uri.path();
    let outgoing = uri
        .query()
        .is_some_and(|q| q.contains("direction=outgoing"));
    let edge = |dependent: &Uuid| {
        json!({"id":Uuid::new_v5(dependent, b"aq.test.dependent"),"workspace_id":workspace,
            "source":task,"target":dependent,"edge_type":"blocks","source_revision":null,
            "target_revision":null,"version":1,"deleted":false,
            "created_at":"2026-01-01T00:00:00Z","description":null})
    };
    let page = |items: Vec<Value>| json!({"total":items.len(),"items":items,"next_cursor":null});
    if path.ends_with(&format!("/nodes/{task}/relationships")) {
        return Some(page(if outgoing {
            dependents.iter().map(edge).collect()
        } else {
            vec![]
        }));
    }
    let dependent = dependents
        .iter()
        .find(|d| path.contains(&format!("/nodes/{d}/")))?;
    if path.ends_with("/relationships") {
        return Some(page(if outgoing {
            vec![]
        } else {
            vec![edge(dependent)]
        }));
    }
    // The task completes only in mode 10; until then it blocks its dependents.
    let open: Vec<Uuid> = (mode != 10).then_some(task).into_iter().collect();
    path.ends_with("/readiness").then(|| {
        json!({"ready":open.is_empty(),"total_blockers":1,"satisfied_blockers":1-open.len(),
            "unsatisfied_blocker_ids":open,"unsatisfied_blockers_truncated":false})
    })
}

fn take_fault(counter: &AtomicU8) -> bool {
    counter
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok()
}

/// Graph reports a complete context and an empty, ready blocker aggregate.
pub const READY_WITHOUT_BLOCKERS: u8 = 20;
/// `(edge_id, blocker_id, blocker_state)` rows of Graph's cross-project dependency list.
pub type CrossEdges = Arc<std::sync::Mutex<Vec<(Uuid, Uuid, &'static str)>>>;
pub struct Case {
    pub env: SelectionFixture,
    pub request: Poll,
    pub mode: Arc<AtomicU8>,
    pub controlled_clock: Option<Arc<std::sync::atomic::AtomicI64>>,
    pub observation_entered: Arc<tokio::sync::Semaphore>,
    pub observation_resume: Arc<tokio::sync::Semaphore>,
    pub refused_retention: Arc<std::sync::Mutex<Option<(Uuid, u32)>>>,
    pub export_journal: Arc<ExportJournal>,
    source_pins: Arc<Mutex<BTreeMap<Uuid, String>>>,
    pub source_inventories: Arc<Mutex<BTreeMap<(Uuid, String), Value>>>,
    pub lfs_manifests: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    pub lfs_peer: Arc<LfsPeer>,
    /// What the synthetic aq-git peer lost (task be0615fc: central aq-git was replaced).
    pub source_loss: Arc<SourceLoss>,
    /// A second ready task of lower priority, listed in modes 7 and 13 (and on a second page in mode 11). Mode 8 closes the task; mode 10 completes it.
    /// Modes 14-16 truncate the task's Context, which omits its 120 or more
    /// blockers: Graph's aggregate says all are complete (14), that
    /// [`open_blocker`] is not (15), or does not answer (16).
    pub second_task: Uuid,
    /// The task's Graph metadata (outside mode 5). A Graph `update_node` replaces it.
    pub metadata: Arc<std::sync::Mutex<Value>>,
    pub labels: Arc<std::sync::Mutex<Vec<String>>>,
    /// The synthetic Graph peer's base URL.
    pub graph_url: String,
    /// Each `add_edge` the synthetic Graph peer committed.
    pub edges: Arc<std::sync::Mutex<Vec<Value>>>,
    /// Direct `blocks` prerequisites of the task, `(task_id, task_state)`,
    /// returned in its Graph Context (for example a cross-project child task).
    pub blockers: Arc<std::sync::Mutex<Vec<(Uuid, &'static str)>>>,
    /// Cross-project prerequisites appear in the aggregate, outside local Context.
    pub remote_blockers: Arc<std::sync::Mutex<Vec<(Uuid, &'static str)>>>,
    /// Cross-project `blocks` edges into the task as Graph's dependency list
    /// reports them, `(edge_id, blocker_id, blocker_state)`: neither the
    /// aggregate nor the ready list counts them, as a Graph that leaves remote
    /// edges out of readiness does. Each committed cross-project add is
    /// listed here with an active blocker.
    pub cross_edges: CrossEdges,
    /// Tasks that wait on the task (Graph `blocks` edges from it), for example
    /// [`Case::second_task`]. Empty by default; when set, Graph answers both
    /// ends' relationship pages and reports each one unready until the task
    /// completes (mode 10).
    pub dependents: Arc<std::sync::Mutex<Vec<Uuid>>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// Central aq-git state the synthetic peer lost, and what it retained again.
#[derive(Default)]
pub struct SourceLoss {
    /// Retention handles the peer no longer holds: `retention.inspect` answers them released.
    pub lost_handles: Mutex<std::collections::BTreeSet<Uuid>>,
    /// Retention handles that actively hold another commit (`b…`) than they were given.
    pub changed_handles: Mutex<std::collections::BTreeSet<Uuid>>,
    /// Commits central aq-git does not have: `inspect` refuses them as not found.
    pub missing_commits: Mutex<std::collections::BTreeSet<String>>,
    /// The remote has the task branches: `repo.retain_ref` of one fetches every missing
    /// commit. Otherwise a task branch is not found while a commit is missing.
    pub remote_has_task_refs: std::sync::atomic::AtomicBool,
    /// Every `repo.retain_ref` of a task branch while a commit was missing.
    pub task_ref_fetches: Mutex<Vec<Value>>,
    /// Every `candidate.create` that retained a replacement base again.
    pub retained_again: Mutex<Vec<Value>>,
    /// The repository binding generation central aq-git answers with (0: the fixture's 1),
    /// raised as a `project.binding.refs.add` raises it (task b56041f3).
    pub binding_generation: std::sync::atomic::AtomicU64,
    /// The head `repo.observation` reads on the remote's main when it moved past the commit
    /// the project policy's own retention handle holds (`a…` otherwise).
    pub remote_main: Mutex<Option<String>>,
}
impl SourceLoss {
    pub fn generation(&self) -> u64 {
        self.binding_generation.load(Ordering::SeqCst).max(1)
    }
}

#[derive(Default)]
pub struct LfsPeer {
    pub fault: Mutex<Option<&'static str>>,
    pub reads: AtomicU8,
    /// (lease, main) -> the merged commit (present in the served bare
    /// repository), or `conflict`.
    pub return_heads: Mutex<BTreeMap<(String, String), String>>,
    /// Every returned-checkout operation the peer answered, in order.
    pub return_operations: Mutex<Vec<Value>>,
    /// Answer a returned-checkout merge as an aq-git without it does.
    pub refuse_returns: std::sync::atomic::AtomicBool,
    /// A concurrent push moves this ref to this commit while the lease is
    /// being retained.
    pub push_during_return: Mutex<Option<(String, String)>>,
    pub checkpoint_uploads: Mutex<Vec<Uuid>>,
    /// Central verified LFS objects by (repository, SHA-256).
    pub store: Mutex<BTreeMap<(String, String), Vec<u8>>>,
    /// Every serialized checkpoint, upload and release request, in order.
    pub requests: Mutex<Vec<Value>>,
    /// Commit the next checkpoint upload and then drop its reply (a crash
    /// after central acceptance and before the response).
    pub lose_upload_reply: std::sync::atomic::AtomicBool,
    /// Fail the next release after central deletion, before its reply.
    pub lose_release_reply: std::sync::atomic::AtomicBool,
    /// Objects the repository's central credential profile may not read.
    pub denied: Mutex<std::collections::BTreeSet<String>>,
    /// The central binding moved on: every LFS read or upload refuses with
    /// `binding_generation_mismatch`.
    pub wrong_generation: std::sync::atomic::AtomicBool,
    /// The upstream is unreachable: only verified central copies serve.
    pub upstream_offline: std::sync::atomic::AtomicBool,
    /// Upstream objects by SHA-256 besides the fixture asset.
    pub upstream: Mutex<BTreeMap<String, Vec<u8>>>,
    /// Advertise aq-git's verified candidate exchange (Git LFS L9b); its Git
    /// HTTP routes are then served by the test's own scripted socket.
    pub source_exchange: std::sync::atomic::AtomicBool,
}

/// The refusal aq-git 0.2.0 gives an operation it does not register.
fn return_unsupported() -> Value {
    json!({"refused":{"code":"unsupported_feature","message":"operation is not implemented or enabled",
        "details":null,"retry":"manual"}})
}

pub fn lfs_fixture_bytes() -> Vec<u8> {
    (0..=255).cycle().take(256 * 4096).collect()
}

/// The Git LFS pointer text of `bytes`.
pub fn lfs_pointer(bytes: &[u8]) -> String {
    format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
        Digest::of(bytes).as_str(),
        bytes.len()
    )
}

fn git_dir(bare: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(bare)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8(out.stdout).unwrap())
}

/// Every LFS object named by the tree of any commit of `base..head`,
/// reverted intermediate revisions included, as the trusted peer derives it.
pub fn lfs_range(bare: &Path, base: &str, head: &str) -> Option<BTreeMap<String, u64>> {
    let mut objects = BTreeMap::new();
    for commit in git_dir(bare, &["rev-list", &format!("{base}..{head}")])?.lines() {
        for entry in git_dir(bare, &["ls-tree", "-r", "-l", commit])?.lines() {
            let (meta, _path) = entry.split_once('\t')?;
            let fields: Vec<&str> = meta.split_whitespace().collect();
            if fields[1] != "blob" || fields[3].parse::<u64>().ok()? > 200 {
                continue;
            }
            let text = git_dir(bare, &["cat-file", "blob", fields[2]])?;
            let mut lines = text.lines();
            if lines.next() != Some("version https://git-lfs.github.com/spec/v1") {
                continue;
            }
            let sha = lines.next()?.strip_prefix("oid sha256:")?.to_owned();
            let size = lines.next()?.strip_prefix("size ")?.parse().ok()?;
            objects.insert(sha, size);
        }
    }
    Some(objects)
}

impl LfsPeer {
    /// Verified central bytes of `sha` in `repo`, else (upstream online) the
    /// upstream copy; the cause when neither serves.
    fn central(&self, repo: &str, sha: &str, upstream: bool) -> Result<Vec<u8>, &'static str> {
        if self.denied.lock().unwrap().contains(sha) {
            return Err("denied");
        }
        if let Some(bytes) = self.store.lock().unwrap().get(&(repo.into(), sha.into())) {
            return if Digest::of(bytes).as_str() == sha {
                Ok(bytes.clone())
            } else {
                Err("corrupt")
            };
        }
        if !upstream || self.upstream_offline.load(Ordering::SeqCst) {
            return Err("missing");
        }
        let fixture = lfs_fixture_bytes();
        if Digest::of(&fixture).as_str() == sha {
            return Ok(fixture);
        }
        self.upstream
            .lock()
            .unwrap()
            .get(sha)
            .cloned()
            .ok_or("missing")
    }

    /// Why a range object is not verified centrally, if it is not.
    pub fn coverage_cause(&self, repo: &str, sha: &str) -> Option<&'static str> {
        self.central(repo, sha, false).err()
    }

    fn generation_refused(&self) -> Option<Value> {
        self.wrong_generation.load(Ordering::SeqCst).then(|| {
            json!({"refused":{"code":"binding_generation_mismatch","message":"the repository binding changed","details":{},"retry":"refresh_inputs"}})
        })
    }

    fn answer(
        &self,
        request: &Value,
        root: &Path,
        manifests: &BTreeMap<String, Vec<u8>>,
    ) -> (Value, Option<Vec<u8>>) {
        if let Some(refused) = self.generation_refused() {
            return (refused, None);
        }
        let params = &request["params"];
        let repo = request["repository_id"].as_str().unwrap().to_owned();
        let fault = *self.fault.lock().unwrap();
        let upstream = fault.filter(|f| matches!(*f, "missing" | "denied" | "corrupt"));
        let fixture = lfs_fixture_bytes();
        let fixture_digest = aq_admission::Digest::of(&fixture);
        if let Some(checkpoint) = params.get("checkpoint") {
            // A retained range read: only an object of that exact range, and
            // only from verified central custody.
            assert_eq!(request["operation"], "source.lfs_object");
            self.reads.fetch_add(1, Ordering::SeqCst);
            let bare = root.join("git-http-repositories").join(&repo);
            let sha = params["sha256"].as_str().unwrap();
            let range = lfs_range(
                &bare,
                checkpoint["base"].as_str().unwrap(),
                checkpoint["head"].as_str().unwrap(),
            );
            if range.as_ref().and_then(|r| r.get(sha)) != params["size"].as_u64().as_ref() {
                return (
                    json!({"refused":{"code":"not_found","message":"object outside the range","details":{},"retry":"manual"}}),
                    None,
                );
            }
            let header = json!({"checkpoint":checkpoint,"sha256":sha,"size":params["size"]});
            return match self.central(&repo, sha, false) {
                Ok(bytes) => (header, Some(bytes)),
                Err(cause) => {
                    let mut header = header;
                    header["failure"] = json!(cause);
                    (header, None)
                }
            };
        }
        let descriptor = &params["descriptor"];
        assert_eq!(descriptor["repository_id"], request["repository_id"]);
        assert_eq!(
            descriptor["binding_generation"],
            request["expected_binding_generation"]
        );
        if request["operation"] == "source.lfs_check" {
            let failure = upstream
                .map(|cause| json!({"sha256":fixture_digest,"size":fixture.len(),"cause":cause}))
                .or_else(|| {
                    let bytes = manifests.get(descriptor["manifest_sha256"].as_str()?)?;
                    let manifest: Value = serde_json::from_slice(bytes).ok()?;
                    let mut seen = std::collections::BTreeSet::new();
                    manifest["entries"].as_array()?.iter().find_map(|e| {
                        let sha = e["sha256"].as_str()?;
                        // Each distinct object is verified once.
                        if !seen.insert(sha.to_owned()) {
                            return None;
                        }
                        let cause = self.central(&repo, sha, true).err()?;
                        Some(json!({"sha256":sha,"size":e["size"],"cause":cause}))
                    })
                });
            return (
                json!({"descriptor":descriptor,"available":failure.is_none(),"failure":failure}),
                None,
            );
        }
        self.reads.fetch_add(1, Ordering::SeqCst);
        let sha = params["sha256"].as_str().unwrap();
        let size = params["size"].as_u64().unwrap();
        let (mut data, failure) = match upstream {
            Some(cause) => (fixture, Some(cause)),
            None => match self.central(&repo, sha, true) {
                Ok(bytes) => (bytes, None),
                Err(cause) => (Vec::new(), Some(cause)),
            },
        };
        let response = json!({"descriptor":descriptor,"sha256":sha,"size":size,"failure":failure});
        let len = data.len();
        match fault {
            Some("interrupted") => data.truncate(len / 2),
            Some("changed") => data[len - 1] ^= 1,
            Some("overlong") => data.push(0),
            _ => {}
        }
        (response, failure.is_none().then_some(data))
    }
}
impl Drop for Case {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}
impl Case {
    pub async fn retain_fixture_child(&self, project: Uuid, repo: Uuid, commit: &str) {
        let handle = Uuid::new_v4();
        self.source_pins
            .lock()
            .unwrap()
            .insert(handle, commit.to_owned());
        sqlx::query(
            "INSERT INTO profiled_main_syncs (project_id,repository_id,binding_generation,
            reference,retention_handle,head,synced_at_ms,recorded_at_ms)
            VALUES ($1,$2,1,'refs/heads/main',$3,$4,1,1)",
        )
        .bind(project)
        .bind(repo)
        .bind(handle)
        .bind(commit)
        .execute(&self.env.env.pool)
        .await
        .unwrap();
    }

    pub async fn pin_source(&mut self, commit: String) -> Uuid {
        let handle = Uuid::new_v4();
        self.source_pins
            .lock()
            .unwrap()
            .insert(handle, commit.clone());
        let config = Arc::make_mut(&mut self.env.env.state.config);
        let profiled = Arc::make_mut(config.profiled_execution.as_mut().unwrap());
        profiled.revision += 1;
        let policy = &mut profiled.projects[0];
        policy.retention_handle = handle;
        policy.source = aq_admission::SourceSelection::Immutable {
            object: aq_admission::ObjectId {
                format: aq_admission::ObjectFormat::Sha1,
                hex: commit,
            },
        };
        policies::install(&self.env.env.state).await.unwrap();
        handle
    }
}
/// The one incomplete blocker Graph's aggregate names for `task` in mode 15.
pub fn open_blocker(task: Uuid) -> Uuid {
    Uuid::new_v5(&task, b"aq.test.open-blocker")
}
fn art(id: &str, body: &str) -> ArtifactRef {
    super::profiled::artifact(id, body.as_bytes())
}
/// Actual-owner base only. No synthetic model registry, node snapshot, runtime,
/// Graph/Git peer, heartbeat, inventory, health or Poll is installed by this path.
/// The outer caller owns real process evidence and actual recipe qualification.
pub async fn setup_actual(
    input: &selection::ActualSetup,
) -> anyhow::Result<selection::ActualSelectionFixture> {
    selection::setup_actual(input).await
}
pub async fn setup() -> Case {
    Box::pin(setup_projects(None)).await
}

/// Add one project with its own Graph workspace and task, sharing the fixture repository.
pub async fn setup_projects(additional: Option<aq_selection::TaskLineage>) -> Case {
    setup_with(additional, false, None, None, false, false).await
}

pub async fn setup_with_secondary_provider() -> Case {
    Box::pin(setup_with(None, true, None, None, false, false)).await
}

pub async fn setup_with_task_body(body: &str) -> Case {
    Box::pin(setup_with(None, false, Some(body), None, false, false)).await
}

pub async fn setup_with_policy(policy: &str) -> Case {
    Box::pin(setup_with(None, false, None, Some(policy), false, false)).await
}

#[cfg(feature = "project_environments")]
pub async fn setup_hosted_workspace() -> Case {
    Box::pin(setup_with(None, false, None, None, true, false)).await
}

pub async fn setup_source_features() -> Case {
    Box::pin(setup_with(None, false, None, None, false, true)).await
}
async fn setup_with(
    additional: Option<aq_selection::TaskLineage>,
    secondary: bool,
    body: Option<&str>,
    policy: Option<&str>,
    hosted_workspace: bool,
    source_features: bool,
) -> Case {
    let mut env = selection::selection_fixture_with_secondary(secondary).await;
    let pool = env.env.pool.clone();
    // This lane intentionally installs the frozen guard explicitly. Ordered
    // registration26/27 is independently owned/qualified by the schema lane.
    let schema: String =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_one(&pool)
            .await
            .unwrap();
    if schema.parse::<u32>().unwrap() < 27 {
        sqlx::raw_sql(include_str!(
            "../../migrations/0027_native_definition_identities.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
    }
    let mut tasks = vec![];
    let mode = Arc::new(AtomicU8::new(0));
    let task = env.lineage.task_id;
    let workspace = env.lineage.workspace_id;
    let repository = env.frozen.project.binding.repository_id;
    let node = json!({"id":task,"workspace_id":workspace,"kind":"task","version":1,"content_revision":1,"title":"Synthetic native admission task","body":"Read the scoped source and report evidence.","acceptance_criteria":"Report exact inspected revisions.","labels":[],"metadata":{},"task_state":"active","verification":"unverified","provenance":[],"retired":false,"deleted":false,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","created_by":"fixture","last_verified_by":null,"last_verified_at":null,"retirement_reason":null,"content_type":null,"summary":null,"summary_of_revision":null,"valid_from":null,"valid_until":null,"review_at":null,"successor_id":null});
    let node = match body {
        Some(body) => {
            let mut node = node;
            node["body"] = json!(body);
            node
        }
        None => node,
    };
    let second_task = Uuid::new_v5(&task, b"aq.test.second-ready-task");
    let mut second = node.clone();
    second["id"] = json!(second_task);
    second["title"] = json!("Second synthetic native task");
    // A task AQ created carries its project, which a supervisor's task scope check reads.
    second["metadata"] = json!({"aq:priority": -1, "aq:project_id": env.lineage.project_id});
    let other = additional.as_ref().map(|lineage| {
        let mut node = node.clone();
        node["id"] = json!(lineage.task_id);
        node["workspace_id"] = json!(lineage.workspace_id);
        node["title"] = json!("Additional project's native task");
        (format!("/v1/workspaces/{}/", lineage.workspace_id), node)
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer_mode = mode.clone();
    let labels = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let peer_labels = labels.clone();
    let metadata = Arc::new(std::sync::Mutex::new(json!({})));
    let (peer_metadata, written) = (metadata.clone(), metadata.clone());
    let observation_entered = Arc::new(tokio::sync::Semaphore::new(0));
    let observation_resume = Arc::new(tokio::sync::Semaphore::new(0));
    let peer_entered = observation_entered.clone();
    let peer_resume = observation_resume.clone();
    let updated = node.clone();
    let edges = Arc::new(std::sync::Mutex::new(Vec::new()));
    let added = edges.clone();
    let blockers = Arc::new(std::sync::Mutex::new(Vec::<(Uuid, &'static str)>::new()));
    let peer_blockers = blockers.clone();
    let remote_blockers = Arc::new(std::sync::Mutex::new(Vec::<(Uuid, &'static str)>::new()));
    let peer_remote_blockers = remote_blockers.clone();
    let dependents = Arc::new(std::sync::Mutex::new(Vec::<Uuid>::new()));
    let peer_dependents = dependents.clone();
    let mutations = axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
        let mut node = updated.clone();
        let op = &body["operations"][0];
        if op["op"] == "add_edge" {
            let edge = json!({"id":op["id"],"workspace_id":workspace,"source":op["source"],"target":op["target"],"edge_type":op["edge_type"],"source_revision":null,"target_revision":null,"version":1,"deleted":false,"created_at":"2026-01-01T00:00:00Z","description":null});
            added.lock().unwrap().push(edge.clone());
            let result = json!({"change_set_id":Uuid::new_v4(),"results":[edge]});
            return std::future::ready(([("X-AQ-Graph-API-Version", "1")], axum::Json(result)));
        }
        assert_eq!(
            (&op["op"], &op["id"]),
            (&json!("update_node"), &json!(task))
        );
        *written.lock().unwrap() = op["patch"]["metadata"].clone();
        node["metadata"] = op["patch"]["metadata"].clone();
        let result = json!({"change_set_id":Uuid::new_v4(),"results":[node]});
        std::future::ready(([("X-AQ-Graph-API-Version", "1")], axum::Json(result)))
    });
    let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
        let listed_blockers = peer_blockers.lock().unwrap().clone();
        let remote_blockers = peer_remote_blockers.lock().unwrap().clone();
        let dependents = peer_dependents.lock().unwrap().clone();
        let mut node = node.clone();
        let other = other.clone();
        node["metadata"] = peer_metadata.lock().unwrap().clone();
        node["labels"] = json!(*peer_labels.lock().unwrap());
        let second = second.clone();
        let mode = peer_mode.load(Ordering::SeqCst);
        let entered = peer_entered.clone();
        let resume = peer_resume.clone();
        async move {
            if let Some((prefix, node)) = other.filter(|(prefix, _)| uri.path().starts_with(prefix)) {
                let path = uri.path().strip_prefix(&prefix).unwrap();
                let value = match path {
                    "ready" | "nodes" => json!({"items":[node],"next_cursor":null}),
                    path if path.starts_with("ready/") => json!({"items":[node],"next_cursor":null}),
                    path if path.ends_with("/readiness") => json!({"ready":true,"total_blockers":0,"satisfied_blockers":0,"unsatisfied_blocker_ids":[],"unsatisfied_blockers_truncated":false}),
                    path if path.ends_with("/context") => json!({"node":node,"nodes":[],"edges":[],"pinned_revisions":[],"truncated":false,"omitted_relationships":{}}),
                    _ => node,
                };
                return ([("X-AQ-Graph-API-Version", "1")], axum::Json(value));
            }
            let exact = uri.path().rsplit_once("/ready/").map(|(_, id)| id);
            if (mode == 6 && (uri.path().ends_with("/ready") || exact.is_some()))
                || (mode == 12 && uri.path().ends_with("/context"))
            {
                // Exact external-observation boundary; normal fixtures never arm
                // this mode. Permits prevent lost notifications in race tests.
                entered.add_permits(1);
                tokio::time::timeout(std::time::Duration::from_secs(2), resume.acquire())
                    .await
                    .expect("bounded synthetic observation resume")
                    .unwrap()
                    .forget();
            }
            if mode == 4 {
                node["body"] = json!("changed authorized root without CAS increment");
            }
            if mode == 5 {
                node["metadata"] = json!({"private_daemon_note":"not part of startup"});
            }
            if mode == 8 {
                // The owner closed the task in Graph.
                node["task_state"] = json!("canceled");
            }
            if mode == 10 {
                // AQ completed the task.
                node["task_state"] = json!("completed");
            }
            let value = if uri.path().ends_with("/ready") {
                // Mode 11: two pages, the second task behind a cursor.
                let behind = uri.query().is_some_and(|q| q.contains("cursor=page-2"));
                let items = match mode {
                    3 => vec![],
                    7 | 13 => vec![node, second],
                    11 if behind => vec![second],
                    _ => vec![node],
                };
                let next = (mode == 11 && !behind).then_some("page-2");
                json!({"items":items,"next_cursor":next})
            } else if let Some(id) = exact {
                let item = if [3, 8, 10].contains(&mode) {
                    None
                } else if id == task.to_string() {
                    Some(node)
                } else if id == second_task.to_string() && [7, 11, 13].contains(&mode) {
                    Some(second)
                } else {
                    None
                };
                json!({"items":item.into_iter().collect::<Vec<_>>(),"next_cursor":null})
            } else if let Some(page) = dependency_page(&uri, (workspace, task), &dependents, mode) {
                page
            } else if uri.path().ends_with("/context")
                && uri.path().contains(&second_task.to_string())
            {
                json!({"node":second,"nodes":[],"edges":[],"pinned_revisions":[],"truncated":false,"omitted_relationships":{}})
            } else if uri.path().ends_with(&format!("/nodes/{task}")) {
                node
            } else if uri.path().ends_with(&format!("/nodes/{second_task}")) {
                second
            } else if uri.path().ends_with(&format!("/nodes/{task}/readiness"))
                && matches!(mode, 14 | 15 | READY_WITHOUT_BLOCKERS)
            {
                // Mode 16 deliberately falls through to the invalid response.
                let open: Vec<Uuid> = (mode == 15).then(|| open_blocker(task)).into_iter().collect();
                let completed = if mode == READY_WITHOUT_BLOCKERS { 0 } else { 120 };
                json!({"ready":open.is_empty(),"total_blockers":completed + open.len(),"satisfied_blockers":completed,
                    "unsatisfied_blocker_ids":open,"unsatisfied_blockers_truncated":false})
            } else if uri.path().ends_with(&format!("/nodes/{task}/relationships"))
                && mode == READY_WITHOUT_BLOCKERS
            {
                json!({"items":[],"next_cursor":null,"total":0})
            } else if uri.path().ends_with(&format!("/nodes/{task}/relationships"))
                && mode == 14
            {
                // The 120 completed blockers' `blocks` edges, 50 to a page,
                // each page after the edge its cursor names.
                let edges: Vec<Value> = (0..120u128)
                    .map(|n| {
                        let id = Uuid::from_u128(n + 1);
                        json!({"id":id,"workspace_id":workspace,"source":Uuid::new_v5(&task, &n.to_be_bytes()),
                            "target":task,"edge_type":"blocks","source_revision":null,"target_revision":null,
                            "version":1,"deleted":false,"created_at":"2026-01-01T00:00:00Z","description":null})
                    })
                    .collect();
                let after = uri.query().and_then(|q| {
                    q.split('&').find_map(|kv| kv.strip_prefix("cursor="))
                });
                let start = after.map_or(0, |c| {
                    edges.iter().position(|e| e["id"] == c).unwrap() + 1
                });
                let page: Vec<Value> = edges.iter().skip(start).take(50).cloned().collect();
                let next = (start + page.len() < edges.len()).then(|| page.last().unwrap()["id"].clone());
                json!({"items":page,"next_cursor":next,"total":edges.len()})
            } else if uri.path().ends_with("/readiness") && mode != 16 {
                let for_task = uri.path().ends_with(&format!("/nodes/{task}/readiness"));
                let all: Vec<_> = listed_blockers.iter().chain(&remote_blockers).filter(|_| for_task).collect();
                let open: Vec<_> = all.iter().filter(|(_, state)| *state != "completed").map(|(id, _)| *id).collect();
                json!({"ready":open.is_empty() && ![3, 8, 10].contains(&mode),
                    "total_blockers":all.len(),"satisfied_blockers":all.len()-open.len(),
                    "unsatisfied_blocker_ids":open,"unsatisfied_blockers_truncated":false})
            } else if uri.path().ends_with("/context") {
                if mode == 1 {
                    node["version"] = json!(2);
                }
                if mode == 2 {
                    node["body"] = json!("different content without ready CAS");
                }
                // Modes 14-16: the bounded Context leaves out the task's blockers.
                let omitted = match mode {
                    14 | 16 => json!({"blocks":120}),
                    15 => json!({"blocks":121}),
                    _ => json!({}),
                };
                let truncated = !omitted.as_object().unwrap().is_empty();
                let mut nodes = Vec::new();
                let mut edges = Vec::new();
                for (id, state) in &listed_blockers {
                    let mut blocker = node.clone();
                    blocker["id"] = json!(id);
                    blocker["title"] = json!("Blocking child task");
                    blocker["task_state"] = json!(state);
                    blocker["metadata"] = json!({});
                    nodes.push(blocker);
                    edges.push(json!({"id":Uuid::new_v5(id, b"aq.test.blocks"),"workspace_id":workspace,
                        "source":id,"target":task,"edge_type":"blocks","source_revision":null,
                        "target_revision":null,"version":1,"deleted":false,
                        "created_at":"2026-01-01T00:00:00Z","description":null}));
                }
                json!({"node":node,"nodes":nodes,"edges":edges,"pinned_revisions":[],"truncated":truncated,"omitted_relationships":omitted})
            } else {
                json!({"items":[],"next_cursor":null})
            };
            ([("X-AQ-Graph-API-Version", "1")], axum::Json(value))
        }
    }));
    let cross_edges = edges.clone();
    let cross_listed: CrossEdges = Arc::default();
    let (cross_added, cross_read) = (cross_listed.clone(), cross_listed.clone());
    let cross = axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
        let edge = json!({"id":body["operation_id"],"source":body["change"]["blocker_id"],
            "target":body["task_id"],"edge_type":"blocks"});
        cross_edges.lock().unwrap().push(edge);
        let id = |v: &Value| v.as_str().unwrap().parse::<Uuid>().unwrap();
        let (edge, blocker) = (id(&body["operation_id"]), id(&body["change"]["blocker_id"]));
        let mut listed = cross_added.lock().unwrap();
        if !listed.iter().any(|(e, ..)| *e == edge) {
            listed.push((edge, blocker, "active"));
        }
        std::future::ready((
            [("X-AQ-Graph-API-Version", "1")],
            axum::Json(json!({"edge_id":body["operation_id"],"version":"2"})),
        ))
    })
    .get(move |uri: axum::http::Uri| {
        // Echo the queried task, as Graph does; only the root task has edges here.
        let queried = uri.query().and_then(|q| {
            q.split('&')
                .find_map(|kv| kv.strip_prefix("task_id="))
                .and_then(|id| id.parse::<Uuid>().ok())
        });
        let for_task = queried == Some(task);
        let remote_project = Uuid::new_v5(&task, b"aq.test.remote-project");
        let items: Vec<Value> = cross_read
            .lock()
            .unwrap()
            .iter()
            .filter(|_| for_task)
            .map(|(edge, blocker, state)| {
                json!({"edge_id":edge,"direction":"incoming","satisfied":*state == "completed",
                    "other":{"project_id":remote_project,"workspace_id":Uuid::new_v5(&task, b"aq.test.remote-workspace"),
                        "task_id":blocker,"title":"Remote prerequisite","task_state":state}})
            })
            .collect();
        std::future::ready((
            [("X-AQ-Graph-API-Version", "1")],
            axum::Json(json!({"task_id":queried,"version":"1","can_add":true,"items":items,"next_cursor":null})),
        ))
    });
    let app = app
        .route("/v1/workspaces/{workspace}/mutations", mutations)
        .route(
            "/v1/workspaces/{workspace}/cross-project-dependencies",
            cross,
        );
    tasks.push(tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    }));
    let token = env.env._dir.path().join("graph-token");
    env.env.state.agent_access = Some(Arc::new(
        aq_server::agent_access::Runtime::new(&aq_server::agent_access::AgentAccessConfig {
            graph_url: format!("http://{addr}"),
            graph_token_file: token,
            credential_ttl_ms: 10000,
            mutation_actor_id: None,
        })
        .await
        .unwrap(),
    ));
    let policy_body = policy.unwrap_or("Synthetic owner policy: scoped read and mandatory review.");
    env.env.body["policy"] = json!({"identity":"native-test-policy","revision":"1","digest":Digest::of(policy_body.as_bytes())});
    env.env.app = aq_server::build_admin_router(env.env.state.clone());
    let (status, body) = selection::call(
        &env.env.app,
        &selection::path(),
        Some(json!({"operation_id":Uuid::new_v4(),"expected_revision":1,"binding":env.env.body})),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let runtime = art("native-test-runtime", "Synthetic runtime definition");
    let runtime_q = art(
        "native-test-runtime-qualification",
        "Synthetic runtime evidence",
    );
    let mut capabilities = [
        "aq.profiled-launch",
        "aq.terminal",
        "aq.harness.startup-context",
        "aq.harness.confined-worktree",
        "aq.harness.stop",
    ]
    .into_iter()
    .map(|id| aq_session_protocol::Capability {
        id: aq_admission::Text::new(id).unwrap(),
        version: 1,
    })
    .collect::<Vec<_>>();
    if hosted_workspace {
        let container = aq_selection::ConfinementMode::Container.capability();
        let capability = aq_session_protocol::Capability {
            id: aq_admission::Text::new(container).unwrap(),
            version: 1,
        };
        capabilities.push(capability.clone());
        env.input.node.harnesses[0].capabilities.push(capability);
    }
    if source_features {
        for id in ["lfs_v1", "submodule_v1"] {
            let capability = aq_session_protocol::Capability {
                id: aq_admission::Text::new(id).unwrap(),
                version: 1,
            };
            capabilities.push(capability.clone());
            env.input.node.harnesses[0].capabilities.push(capability);
        }
        // A worker with node Git also starts repair tasks on a leased branch (P9).
        capabilities.push(aq_session_protocol::Capability {
            id: aq_admission::Text::new("leased_branch_v1").unwrap(),
            version: 1,
        });
        sqlx::query("UPDATE intelligence_node_snapshots SET snapshot=$2 WHERE node_id=$1")
            .bind(env.env.node)
            .bind(serde_json::to_value(&env.input.node).unwrap())
            .execute(&pool)
            .await
            .unwrap();
    }
    let features = vec![
        Feature::ArtifactTransferV1,
        Feature::ServerMaterialV1,
        Feature::DurableHostJournalV1,
        Feature::HostStopEvidenceV1,
    ];
    let harness = &env.input.node.harnesses[0];
    let credential = &env.input.credentials[0];
    let mut definitions = vec![];
    for (r, body) in [
        (runtime.clone(), "Synthetic runtime definition".to_owned()),
        (runtime_q.clone(), "Synthetic runtime evidence".to_owned()),
        (harness.adapter.clone(), harness.adapter.id.as_str().into()),
        (
            harness.environment.clone(),
            harness.environment.id.as_str().into(),
        ),
        (
            harness.qualification.clone(),
            harness.qualification.id.as_str().into(),
        ),
        (
            credential.profile.clone(),
            credential.profile.id.as_str().into(),
        ),
        (art("native-test-policy", policy_body), policy_body.into()),
    ] {
        definitions.push(Definition::new(r, ArtifactKind::Definition, body).unwrap());
    }
    if secondary {
        let account = &env.input.credentials[1].profile;
        definitions.push(
            Definition::new(
                account.clone(),
                ArtifactKind::Definition,
                account.id.as_str().to_owned(),
            )
            .unwrap(),
        );
    }
    let handle = Uuid::new_v4();
    let mut config = (*env.env.state.config).clone();
    let mut intelligence = config.intelligence.as_ref().unwrap().config.clone();
    intelligence.revision += 1;
    if source_features {
        intelligence.qualified_harnesses = env.input.node.harnesses.clone();
    }
    for c in &mut intelligence.credentials {
        if c.allowed_node_ids.contains(&env.env.node) {
            c.delivery_mode =
                Some(aq_server::intelligence::config::MaterialDeliveryMode::ServerMaterialV1);
        }
    }
    selection::replace_startup_registry(&mut config, intelligence.load().unwrap());
    let mut projects = vec![ProjectPolicy {
        project_id: env.lineage.project_id,
        enabled: true,
        priority: 0,
        source: aq_admission::SourceSelection::Immutable {
            object: aq_admission::ObjectId {
                format: aq_admission::ObjectFormat::Sha1,
                hex: "a".repeat(40),
            },
        },
        retention_handle: handle,
        placement: None,
        agent_grants: None,
    }];
    if let Some(lineage) = additional {
        projects[0].source = aq_admission::SourceSelection::NamedRef {
            reference: aq_admission::Label::new("refs/heads/main").unwrap(),
        };
        let mut binding = env.env.body.clone();
        binding["project_id"] = json!(lineage.project_id);
        binding["graph_workspace_id"] = json!(lineage.workspace_id);
        binding["name"] = json!("Additional native project");
        let prior_scope = format!("project:{}", env.lineage.project_id);
        let scope = format!("project:{}", lineage.project_id);
        for permission in binding["ceilings"]["permissions"].as_array_mut().unwrap() {
            if permission["scope_reference"] == prior_scope {
                permission["scope_reference"] = json!(scope);
            }
        }

        let (status, body) = selection::call(
            &env.env.app,
            &format!("/api/projects/{}", lineage.project_id),
            Some(json!({"operation_id":Uuid::new_v4(),"expected_revision":0,"binding":binding})),
            "owner@localhost",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        projects.push(ProjectPolicy {
            project_id: lineage.project_id,
            priority: -1,
            ..projects[0].clone()
        });
    }
    config.profiled_execution = Some(Arc::new(ProfiledConfig {
        revision: 1,
        qualified_runtimes: vec![QualifiedRuntime {
            backend_kind: hosted_workspace.then_some(aq_selection::BackendKind::DockerLocal),
            runtime: runtime.clone(),
            qualification: runtime_q,
            capabilities: capabilities.clone(),
            features: features.clone(),
            material_delivery: Some(aq_selection::DeliveryCapability {
                adapter: art("native-test-material-delivery", "Delivery adapter"),
                version: 1,
            }),
        }],
        projects,
        definition_bodies: definitions,
    }));
    env.env.state.config = Arc::new(config);
    env.env.app = aq_server::build_admin_router(env.env.state.clone());
    assert_eq!(
        selection::call(
            &env.env.app,
            "/api/intelligence/register",
            Some(json!({})),
            "owner@localhost"
        )
        .await
        .0,
        200
    );
    policies::install(&env.env.state).await.unwrap();
    let aq_selection::ExecutionTarget::Worker { node_id, boot_id } = env.input.node.target else {
        panic!()
    };
    let identity = WorkerIdentity { node_id, boot_id };
    let registration = Register {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        identity: identity.clone(),
        runtime,
        capabilities,
        features,
    };
    let response = post(
        &env.env.state,
        &env.env.credential,
        "/v1/worker/profiled/register",
        serde_json::to_vec(&TransportDocument::Register(registration)).unwrap(),
    )
    .await;
    assert_eq!(response.status(), 200);
    let git = env.env._dir.path().join("native-git");
    let socket = env.env._dir.path().join("native-git.sock");
    create_git_directory(&git);
    let producer = Uuid::new_v4();
    write_git_file(
        git.join("format.json"),
        json!({"format_version":1,"installation_id":producer}).to_string(),
    );
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let root = git.clone();
    // Retained handles the peer created: export transfers and handoff
    // candidates (`candidate.create`), each with the commit it retains.
    let retained = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<
        String,
        (bool, String),
    >::new()));
    let export_clock = env.env.time.clone();
    let export_mode = mode.clone();
    let retention_inspections = Arc::new(AtomicU8::new(0));
    let inspection_entered = observation_entered.clone();
    let inspection_resume = observation_resume.clone();
    let refused_retention = Arc::new(std::sync::Mutex::new(None::<(Uuid, u32)>));
    let refused_by_peer = refused_retention.clone();
    let export_journal = Arc::new(ExportJournal::default());
    let peer_journal = export_journal.clone();
    let source_pins = Arc::new(Mutex::new(BTreeMap::from([(handle, "a".repeat(40))])));
    let peer_pins = source_pins.clone();
    let source_inventories = Arc::new(Mutex::new(BTreeMap::<(Uuid, String), Value>::new()));
    let lfs_manifests = Arc::new(Mutex::new(BTreeMap::<String, Vec<u8>>::new()));
    let lfs_peer = Arc::new(LfsPeer::default());
    let peer_lfs = lfs_peer.clone();
    let source_loss = Arc::new(SourceLoss::default());
    let peer_loss = source_loss.clone();
    let peer_inventories = source_inventories.clone();
    let peer_manifests = lfs_manifests.clone();
    tasks.push(tokio::spawn(async move{use tokio::io::{AsyncBufReadExt,AsyncWriteExt,BufReader};loop{let (stream,_)=listener.accept().await.unwrap();let root=root.clone();let retained=retained.clone();let export_clock=export_clock.clone();let export_mode=export_mode.clone();
        let retention_inspections = retention_inspections.clone();
        let inspection_entered = inspection_entered.clone();
        let inspection_resume = inspection_resume.clone();
        let refused_by_peer = refused_by_peer.clone();
        let journal = peer_journal.clone();
        let pins = peer_pins.clone();
        let inventories = peer_inventories.clone();
        let manifests = peer_manifests.clone();
        let lfs = peer_lfs.clone();
        let loss = peer_loss.clone();
        tokio::spawn(async move{
        let mut reader = BufReader::new(stream);
        let mut line = Vec::new();
        reader.read_until(b'\n',&mut line).await.unwrap();
        // A sibling owner can refuse after this connection opens, before a
        // complete observation request is sent.
        if line.last() != Some(&b'\n') {
            return;
        }
        let r: Value = serde_json::from_slice(&line).unwrap();
        let generation = loss.generation();
        let refused_handle = r["operation"] == "retention.inspect"
            && refused_by_peer.lock().unwrap().as_mut().is_some_and(|(id, count)| {
                let matches = r["params"]["handle_id"] == json!(id);
                *count += u32::from(matches);
                matches
            });
        let export_inspection = r["operation"] == "retention.inspect"
            && r["request_id"].as_str().is_some_and(|id| id.starts_with("profiled-retention-"));
        // Fail every linked-export inspection in mode 17, or just the first in mode 18.
        let fail_inspection = export_inspection
            && (journal.fail_inspection_after
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)) == Ok(1)
                || export_mode.load(Ordering::SeqCst) == 17
                || export_mode.compare_exchange(18, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok());
        if export_inspection
            && export_mode.compare_exchange(EXPIRE_EXPORT_INSPECTION, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok()
        {
            export_clock.fetch_add(30_000, Ordering::SeqCst);
        }
        // The first observation verifies the export; the second fences the
        // assembled offer after its final selection and before publication.
        if export_mode.load(Ordering::SeqCst) == 13
            && export_inspection
            && retention_inspections.fetch_add(1, Ordering::SeqCst) == 1
        {
            inspection_entered.add_permits(1);
            tokio::time::timeout(std::time::Duration::from_secs(4), inspection_resume.acquire())
                .await.expect("resume final publication inspection").unwrap().forget();
        }
        let mode = export_mode.load(Ordering::SeqCst);
        if export_inspection
            && matches!(mode, SLOW_FINAL_INSPECTION | STALLED_FINAL_INSPECTION | STALLED_INITIAL_INSPECTION)
            && retention_inspections.fetch_add(1, Ordering::SeqCst)
                == u8::from(mode != STALLED_INITIAL_INSPECTION)
        {
            journal.inspection_deadline_ms.store(r["deadline_ms"].as_u64().unwrap(), Ordering::SeqCst);
            inspection_entered.add_permits(1);
            inspection_resume.acquire().await.unwrap().forget();
        }
        let mut raw = None;
        let requested_repo = r["repository_id"].as_str().and_then(|v| Uuid::parse_str(v).ok());
        let child_repo = requested_repo.filter(|repo| *repo != repository
            && inventories.lock().unwrap().keys().any(|(id,_)| id == repo));
        let result=match r["operation"].as_str().unwrap(){
            "capabilities" if lfs.source_exchange.load(Ordering::SeqCst) =>
                json!({"git":{"lfs":{"source_exchange":"verified_range_v1"}}}),
            "capabilities" => json!({}),
            "repo.show"=>json!({"repository_id":child_repo.unwrap_or(repository),"binding_generation":generation,"identity":"synthetic-native-repository","mode":"central","object_format":"sha1","feature_profile":"no_attributes_v1"}),
            "repo.retain_ref" if r["params"]["ref"].as_str().is_some_and(|name| name.starts_with("refs/heads/aq/"))
                && !loss.missing_commits.lock().unwrap().is_empty() => {
                loss.task_ref_fetches.lock().unwrap().push(r.clone());
                if loss.remote_has_task_refs.load(Ordering::SeqCst) {
                    loss.missing_commits.lock().unwrap().clear();
                    json!({"ref":r["params"]["ref"],"head":{"algorithm":"sha1","hex":"c".repeat(40)},"retention_handle":r["operation_id"],"synced_at_ms":export_clock.load(Ordering::SeqCst)})
                } else {
                    json!({"refused":{"code":"not_found","message":"no such remote branch","details":{},"retry":"never"}})
                }
            }
            "inspect" if r["params"]["oid"]["hex"].as_str().is_some_and(|oid| loss.missing_commits.lock().unwrap().contains(oid)) =>
                json!({"refused":{"code":"not_found","message":"object not found","details":{},"retry":"never"}}),
            "retention.inspect" if r["params"]["handle_id"].as_str().and_then(|id| id.parse::<Uuid>().ok())
                .is_some_and(|id| loss.lost_handles.lock().unwrap().contains(&id)) =>
                json!({"version":1,"id":r["params"]["handle_id"],"repository_id":child_repo.unwrap_or(repository),"binding_generation":generation,"generation":1,"state":"released","refs":[],"release_operation":null,"release_reason":"lost"}),
            "retention.inspect" if r["params"]["handle_id"].as_str().and_then(|id| id.parse::<Uuid>().ok())
                .is_some_and(|id| loss.changed_handles.lock().unwrap().contains(&id)) =>
                json!({"version":1,"id":r["params"]["handle_id"],"repository_id":child_repo.unwrap_or(repository),"binding_generation":generation,"generation":1,"resource":"transfer","state":"active","refs":[{"name":format!("refs/aq-git/transfers/{}",r["params"]["handle_id"].as_str().unwrap()),"oid":"b".repeat(40)}],"dependencies":[],"release_operation":null,"release_reason":null}),
            "candidate.create" if r["params"]["commit"]["message"] == "Retain replacement source" => {
                loss.retained_again.lock().unwrap().push(r.clone());
                assert_eq!(r["params"]["sources"], json!([]));
                let base = r["params"]["base"].clone();
                let id: Uuid = serde_json::from_value(r["operation_id"].clone()).unwrap();
                pins.lock().unwrap().insert(id, base["hex"].as_str().unwrap().to_owned());
                json!({"candidate_id":r["operation_id"],"state":"ready","candidate":base,"clean_prefix":base,
                    "retention_handle":r["operation_id"],"conflict_step":null,"conflicting_paths":[],
                    "conflict_path_count":0,"conflict_paths_truncated":false})
            }
            "repo.retain_ref"=>json!({"ref":r["params"]["ref"],"head":{"algorithm":"sha1","hex":"a".repeat(40)},"retention_handle":handle,"synced_at_ms":export_clock.load(Ordering::SeqCst)}),
            "repo.observation"=>{let at=export_clock.load(Ordering::SeqCst);json!({"observation_id":Uuid::new_v4(),"started_at_ms":at-1,"completed_at_ms":at,"binding_generation":generation,"covered_refs":["refs/heads/main"],"last_refresh_error":null,"refs":{"refs/heads/main":loss.remote_main.lock().unwrap().clone().unwrap_or_else(||"a".repeat(40))}})},
            "inspect" if export_mode.load(Ordering::SeqCst) == GIT_BUSY_AFTER_EXPORT
                && !retained.lock().unwrap().is_empty() =>
                json!({"refused":{"code":"overloaded","message":"Git reads busy","details":{},"retry":"safe_same_operation"}}),
            "source.lfs_manifest" => {
                let descriptor = &r["params"]["descriptor"];
                let digest = descriptor["manifest_sha256"].as_str().unwrap();
                let offset = r["params"]["offset"].as_u64().unwrap() as usize;
                let count = r["params"]["limit"].as_u64().unwrap() as usize;
                let manifests = manifests.lock().unwrap();
                let bytes = &manifests[digest];
                json!({"descriptor":descriptor,"offset":offset,"bytes":bytes.get(offset..(offset+count).min(bytes.len())).unwrap_or_default()})
            },
            "source.lfs_check" | "source.lfs_object" => {
                let manifests = manifests.lock().unwrap().clone();
                let (reply, object) = lfs.answer(&r, &root, &manifests);
                raw = object;
                reply
            }
            "inspect" => {
                let oid = r["params"]["oid"]["hex"].as_str().unwrap();
                let repo = serde_json::from_value::<Uuid>(r["repository_id"].clone()).unwrap();
                // aq-git also hosts the task refs served over Git HTTP, so a
                // commit pushed there (a successor's lease) inspects as itself.
                let hosted = root.join("git-http-repositories").join(repo.to_string());
                let pushed = hosted.is_dir()
                    && std::process::Command::new("git")
                        .arg("--git-dir").arg(&hosted)
                        .args(["cat-file", "-e", &format!("{oid}^{{commit}}")])
                        .status()
                        .is_ok_and(|s| s.success());
                let remote = loss.remote_main.lock().unwrap().as_deref() == Some(oid);
                let hex = if oid == HANDOFF_CANDIDATE || pushed || remote || pins.lock().unwrap().values().any(|pin| pin == oid) {
                    oid.to_owned()
                } else {
                    "a".repeat(40)
                };
                let mut reply = json!({"oid":{"algorithm":"sha1","hex":hex},"tree":{"algorithm":"sha1","hex":"b".repeat(40)}});
                if let Some(inventory) = inventories.lock().unwrap().get(&(repo, oid.into())) {
                    reply["oid"]["hex"] = json!(oid);
                    reply["source_inventory_v1"] = inventory.clone();
                }
                reply
            },
            "repo.retain_commit" if child_repo.is_some() => {
                let id: Uuid = serde_json::from_value(r["operation_id"].clone()).unwrap();
                let commit = r["params"]["commit"].clone();
                let historical: Uuid = serde_json::from_value(r["params"]["retention_handle"].clone()).unwrap();
                let mut pins = pins.lock().unwrap();
                assert_eq!(pins.get(&historical).map(String::as_str),commit["hex"].as_str());
                pins.insert(id,commit["hex"].as_str().unwrap().into());
                json!({"repository_id":child_repo,"repository_identity":"synthetic-native-repository",
                    "binding_generation":1,"retention_handle":id,"commit":commit})
            },
            "retention.inspect" if fail_inspection => json!({"refused":{"code":"overloaded",
                "message":"private peer reply detail","details":{},"retry":"safe_same_operation"}}),
            "retention.inspect" if refused_handle => json!({"refused":{"code":"unavailable","message":"private peer reply detail","retry":"same_operation"}}),
            "retention.inspect"=>{let id=r["params"]["handle_id"].as_str().unwrap();if let Some(oid)=id.parse::<Uuid>().ok().and_then(|id| pins.lock().unwrap().get(&id).cloned()){json!({"version":1,"id":id,"repository_id":child_repo.unwrap_or(repository),"binding_generation":generation,"generation":1,"state":"active","refs":[{"name":"refs/aq-git/checkpoints/synthetic","oid":oid}],"release_operation":null,"release_reason":null})}else if let Some((true,oid))=retained.lock().unwrap().get(id).cloned(){json!({"version":1,"id":id,"repository_id":child_repo.unwrap_or(repository),"binding_generation":generation,"generation":1,"state":"active","refs":[{"name":format!("refs/aq-git/candidates/{id}/prefix/0"),"oid":oid}],"release_operation":null,"release_reason":null})}else{let oid=retained.lock().unwrap().get(id).map_or_else(||"a".repeat(40),|(_,oid)|oid.clone());json!({"version":1,"id":id,"repository_id":child_repo.unwrap_or(repository),"binding_generation":generation,"generation":1,"resource":"transfer","refs":[{"name":format!("refs/aq-git/transfers/{id}"),"oid":oid}],"state":"active","dependencies":[],"release_operation":null,"release_reason":null})}},
            "artifact.export" => {
                let id = serde_json::from_value(r["operation_id"].clone()).unwrap();
                if let Some(replay) = journal.begin(id, &r) {
                    replay
                } else if take_fault(&journal.deadlines) {
                    inspection_entered.add_permits(1);
                    tokio::time::timeout(std::time::Duration::from_secs(10), inspection_resume.acquire())
                        .await.expect("resume export deadline").unwrap().forget();
                    json!({"refused":{"code":"deadline_exceeded",
                        "message":"request deadline expired waiting for coordination",
                        "details":null,"retry":"safe_same_operation"}})
                } else {
                    if export_mode.load(Ordering::SeqCst) == 9 {
                        export_clock.fetch_add(16000,Ordering::SeqCst);
                    }
                    retained.lock().unwrap().insert(id.to_string(),
                        (false,r["params"]["base"]["hex"].as_str().unwrap().to_owned()));
                    journal.complete(id, &root, producer, &r)
                }
            },
            "operation.show" => journal.show(serde_json::from_value(
                r["params"]["target_operation_id"].clone()).unwrap()),
            // Spec 0016 §5.1: a branch of the fake git-HTTP repository
            // (`aq_delivery::git_grant::fake`) under this root, if it serves one.
            "ref.show"=>{let bare=root.join("git-http-repositories").join(r["repository_id"].as_str().unwrap());let out=std::process::Command::new("git").arg("-C").arg(&bare).args(["rev-parse","--verify","-q"]).arg(format!("{}^{{commit}}",r["params"]["ref"].as_str().unwrap())).output().unwrap();let hex=String::from_utf8(out.stdout).unwrap();let oid=out.status.success().then(||json!({"algorithm":"sha1","hex":hex.trim()}));json!({"ref":r["params"]["ref"],"oid":oid})},
            // A returned checkout through the operations aq-git 0.2.0
            // registers: retain the lease, merge it into main (git-ort-v1),
            // export and scoped import. The Git HTTP fake moves the ref.
            "candidate.create" if r["params"]["commit"]["message"] == "Retain returned task" => {
                lfs.return_operations.lock().unwrap().push(r.clone());
                if let Some((name, oid)) = lfs.push_during_return.lock().unwrap().take() {
                    let bare = root.join("git-http-repositories").join(r["repository_id"].as_str().unwrap());
                    assert!(std::process::Command::new("git").arg("-C").arg(&bare)
                        .args(["update-ref", &name, &oid]).status().unwrap().success());
                }
                let base = r["params"]["base"].clone();
                assert_eq!(r["params"]["sources"], json!([]));
                json!({"candidate_id":r["operation_id"],"state":"ready","candidate":base,"clean_prefix":base,
                    "retention_handle":r["operation_id"],"conflict_step":null,"conflicting_paths":[],
                    "conflict_path_count":0,"conflict_paths_truncated":false,"merge_profile":"git-ort-v1"})
            }
            "candidate.create" if r["params"]["merge_profile"] == "git-ort-v1"
                && r["params"]["commit"]["message"].as_str().is_some_and(|m| m.starts_with("Merge main into aq/")) => {
                lfs.return_operations.lock().unwrap().push(r.clone());
                if lfs.refuse_returns.load(Ordering::SeqCst) {
                    return_unsupported()
                } else {
                let p = &r["params"];
                let main = p["base"]["hex"].as_str().unwrap();
                let lease = p["sources"][0]["oid"]["hex"].as_str().unwrap();
                let known = lfs.return_heads.lock().unwrap().get(&(lease.into(), main.into())).cloned();
                let Some(head) = known else { panic!("unexpected return checkout {p}") };
                let common = json!({"candidate_id":r["operation_id"],"retention_handle":r["operation_id"],
                    "base":p["base"],"sources":p["sources"],"commit":p["commit"],"merge_profile":"git-ort-v1"});
                let mut reply = common;
                if head == "conflict" {
                    reply["state"] = json!("conflicted");
                    reply["candidate"] = Value::Null;
                    reply["clean_prefix"] = p["base"].clone();
                    reply["conflict_step"] = json!(0);
                    reply["conflicting_paths"] = json!([{"encoding":"hex","value":hex::encode("returned.txt")}]);
                    reply["conflict_path_count"] = json!(1);
                    reply["conflict_paths_truncated"] = json!(false);
                } else {
                    let oid = json!({"algorithm":"sha1","hex":head});
                    reply["state"] = json!("ready");
                    reply["candidate"] = oid.clone();
                    reply["clean_prefix"] = oid;
                    reply["conflict_step"] = Value::Null;
                    reply["conflicting_paths"] = json!([]);
                    reply["conflict_path_count"] = json!(0);
                    reply["conflict_paths_truncated"] = json!(false);
                }
                reply
                }
            }
            "artifact.import" if r["params"]["task_ref"].is_string() => {
                lfs.return_operations.lock().unwrap().push(r.clone());
                let p = &r["params"];
                let staged = root.join("artifacts/incoming").join(p["artifact_handle"].as_str().unwrap());
                assert!(staged.join("manifest.json").exists() && staged.join("objects.bundle").exists());
                json!({"operation_id":r["operation_id"],"attempt_id":p["attempt_id"],"base":p["base"],
                    "source":p["source"],"binding_generation":r["expected_binding_generation"],
                    "repository_id":r["repository_id"],"retention_state":"active","historical":false})
            }
            "artifact.import" => {
                let result = import_checkpoint(&root, &r, producer).await;
                if result.get("refused").is_none() {
                    let handle = result["retention_handle"].as_str().unwrap().to_owned();
                    let head = result["source"]["hex"].as_str().unwrap().to_owned();
                    retained.lock().unwrap().insert(handle, (false, head));
                }
                result
            }
            "retention.release" => {
                lfs.return_operations.lock().unwrap().push(r.clone());
                json!({"id":r["params"]["handle_id"],"state":"released"})
            }
            // Spec 0007 S7: the predecessor's saved checkpoint becomes a ready candidate.
            "candidate.create"=>{let op=r["operation_id"].clone();retained.lock().unwrap().insert(op.as_str().unwrap().to_owned(),(true,HANDOFF_CANDIDATE.to_owned()));json!({"candidate_id":op,"state":"ready","candidate":{"algorithm":"sha1","hex":HANDOFF_CANDIDATE},"clean_prefix":{"algorithm":"sha1","hex":HANDOFF_CANDIDATE},"retention_handle":op,"conflict_step":null,"conflicting_paths":[],"conflict_path_count":0,"conflict_paths_truncated":false})},
            "contains" => {
                let bare = root.join("git-http-repositories").join(r["repository_id"].as_str().unwrap());
                let status = std::process::Command::new("git").arg("-C").arg(&bare)
                    .args(["merge-base","--is-ancestor",r["params"]["ancestor"]["hex"].as_str().unwrap(),
                        r["params"]["descendant"]["hex"].as_str().unwrap()])
                    .status().unwrap();
                assert!(matches!(status.code(), Some(0 | 1)));
                json!({"contains":status.success(),"semantics":"strict_commit_ancestry_v1"})
            }
            "source.lfs_checkpoint" | "source.lfs_checkpoint_put" if lfs.wrong_generation.load(Ordering::SeqCst) => {
                lfs.requests.lock().unwrap().push(r.clone());
                lfs.generation_refused().unwrap()
            }
            "source.lfs_checkpoint" | "source.lfs_checkpoint_put" => {
                use tokio::io::AsyncReadExt as _;
                lfs.requests.lock().unwrap().push(r.clone());
                let p = &r["params"];
                let checkpoint = &p["checkpoint"];
                let operation: Uuid = serde_json::from_value(checkpoint["operation_id"].clone()).unwrap();
                let repo = r["repository_id"].as_str().unwrap().to_owned();
                let bare = root.join("git-http-repositories").join(&repo);
                // The trusted peer walks the exact range in central Git.
                let range = lfs_range(&bare, checkpoint["base"].as_str().unwrap(), checkpoint["head"].as_str().unwrap());
                match range {
                    None => json!({"refused":{"code":"not_found","message":"range not in central Git","details":{},"retry":"never"}}),
                    Some(range) if r["operation"] == "source.lfs_checkpoint_put" => {
                        assert_eq!(r["operation_id"], json!(operation));
                        let sha = p["object"]["sha256"].as_str().unwrap().to_owned();
                        let size = p["object"]["size"].as_u64().unwrap();
                        assert_eq!(range.get(&sha), Some(&size), "upload outside the range");
                        let mut packet = Vec::new();
                        (&mut reader).take(size + 2).read_to_end(&mut packet).await.unwrap();
                        // Without the commit byte, exact length and digest
                        // nothing is committed.
                        if packet.pop() != Some(1) || packet.len() as u64 != size || Digest::of(&packet).as_str() != sha {
                            return;
                        }
                        lfs.store.lock().unwrap().insert((repo, sha), packet);
                        lfs.checkpoint_uploads.lock().unwrap().push(operation);
                        if lfs.lose_upload_reply.swap(false, Ordering::SeqCst) {
                            return;
                        }
                        json!({"checkpoint":checkpoint,"object":p["object"]})
                    }
                    Some(range) => {
                        let objects: Vec<Value> = range.iter().map(|(sha, size)| json!({"sha256":sha,"size":size})).collect();
                        // The peer verifies every central copy: an absent one is
                        // missing, a mismatching one corrupt, an unreadable one denied.
                        let causes: Vec<(&String, &u64, &str)> = range.iter()
                            .filter_map(|(sha, size)| lfs.coverage_cause(&repo, sha).map(|cause| (sha, size, cause)))
                            .collect();
                        let missing: Vec<Value> = causes.iter().map(|(sha, size, _)| json!({"sha256":sha,"size":size})).collect();
                        let failures: Vec<Value> = causes.iter().filter(|(_, _, cause)| *cause != "missing")
                            .map(|(sha, size, cause)| json!({"sha256":sha,"size":size,"cause":cause})).collect();
                        let mut reply = json!({"checkpoint":checkpoint,"missing":missing,"objects":objects});
                        if !failures.is_empty() {
                            reply["failures"] = json!(failures);
                        }
                        reply
                    }
                }
            }
            "source.lfs_release" => {
                lfs.requests.lock().unwrap().push(r.clone());
                let repo = r["repository_id"].as_str().unwrap().to_owned();
                let objects = r["params"]["objects"].clone();
                let mut store = lfs.store.lock().unwrap();
                for o in objects.as_array().unwrap() {
                    store.remove(&(repo.clone(), o["sha256"].as_str().unwrap().to_owned()));
                }
                drop(store);
                if lfs.lose_release_reply.swap(false, Ordering::SeqCst) {
                    return;
                }
                json!({"released":objects})
            }
            // Spec 0017 §6.2: the local-only deletion of an attempt's try ref.
            "ref.delete" if r["expected_binding_generation"]!=generation=>json!({"refused":{"code":"binding_generation_mismatch","message":"the binding changed","retry":"never"}}),
            "ref.delete"=>{assert_eq!(r["params"]["remote"],false,"{r}");let bare=root.join("git-http-repositories").join(repository.to_string());let name=r["params"]["ref"].as_str().unwrap();let had=std::process::Command::new("git").arg("-C").arg(&bare).args(["rev-parse","--verify","-q",name]).output().unwrap().status.success();if had{assert!(std::process::Command::new("git").arg("-C").arg(&bare).args(["update-ref","-d",name]).status().unwrap().success());}let outcome=if had{"deleted"}else{"already_absent"};json!({"outcome":outcome,"ref":name,"old":null,"remote":{"requested":false,"outcome":"not_requested"},"local":{"outcome":outcome},"acknowledged_at":"2026-01-01T00:00:00Z"})},
            other=>panic!("unexpected private Git operation {other}"),
        };
        let mut response=match result.get("refused") {Some(error)=>json!({"protocol_version":1,"request_id":r["request_id"],"ok":false,"error":error}),None=>json!({"protocol_version":1,"request_id":r["request_id"],"ok":true,"result":result})};if let Some(op)=r.get("operation_id"){response["operation_id"]=op.clone();
            if r["operation"] == "artifact.export" {
                response["operation_state"] = journal.show(serde_json::from_value(op.clone()).unwrap())["status"].clone();
            }
        }let mut bytes=serde_json::to_vec(&response).unwrap();bytes.push(b'\n');
        let mut stream = reader.into_inner();
        let sent = async {
            stream.write_all(&bytes).await?;
            if let Some(raw) = raw { stream.write_all(&raw).await?; }
            Ok::<_, std::io::Error>(())
        }.await;
        if let Err(error)=sent {
            // A real refusal cancels sibling observations and closes its UDS.
            // Expected cancellation is not a successful response or peer panic.
            assert!(matches!(error.kind(),std::io::ErrorKind::BrokenPipe|std::io::ErrorKind::ConnectionReset),"unexpected synthetic Git response failure");
        }
    });}}));
    crate::common::set_source_limits(&env.env.pool, 4_194_304, 1_048_576).await;
    env.env.state.source_retention = Some(Arc::new(
        aq_server::source_retention::Runtime::new(
            aq_server::source_retention::SourceRetentionConfig {
                keep_per_task: 2,
                max_age: 30 * 86400,
                git_root: git,
                git_socket: socket,
                staging_root: env.env._dir.path().join("native-staging"),
                bulk_concurrency: 1,
                incomplete_ttl_secs: 60,
                git_deadline_ms: 30_000,
            },
        )
        .unwrap(),
    ));
    Case {
        env,
        request: Poll {
            schema_version: 1,
            operation_id: Uuid::new_v4(),
            identity,
            inventory_sequence: 1,
            available: aq_admission::Resources {
                slots: 1,
                memory_bytes: 1_073_741_824,
                cpu_millis: 60000,
                disk_bytes: if source_features {
                    2_147_483_648
                } else {
                    2_097_152
                },
            },
            limit: 1,
            after_offer: None,
        },
        mode,
        controlled_clock: None,
        observation_entered,
        observation_resume,
        refused_retention,
        export_journal,
        source_pins,
        source_inventories,
        blockers,
        remote_blockers,
        cross_edges: cross_listed,
        dependents,
        lfs_manifests,
        lfs_peer,
        source_loss,
        second_task,
        metadata,
        labels,
        graph_url: format!("http://{addr}"),
        edges,
        tasks,
    }
}
/// Saves selection defaults that `edit` changes, as the owner would in
/// Settings. Every level of the fixture uses the defaults, so the next offer
/// runs under them; an attempt already offered keeps the snapshot it has.
pub async fn pin_policy(c: &mut Case, edit: impl Fn(&mut aq_profiles::roles::SelectionDefaults)) {
    let pool = &c.env.env.pool;
    let settings = aq_role_settings::settings(pool).await.unwrap();
    let mut defaults = settings.selection_defaults.clone();
    edit(&mut defaults);
    let revision = settings.selection_defaults_revision;
    let (actor, op) = (c.env.actor, Uuid::new_v4());
    aq_role_settings::save_selection_defaults(
        aq_role_settings::Writer::new(pool, actor, 1).edit(revision, op),
        &defaults,
    )
    .await
    .unwrap();
    c.env.snapshot = super::roles::active(pool).await;
}
/// The published attempt fails: synthetic stopped, retained and quiescent
/// owner facts (written with guards bypassed in this disposable database).
/// It keeps its task claim.
pub async fn fail(c: &Case, attempt: Uuid) {
    use aq_server::execution::{
        authority::hot::HotState,
        profiled::{Effects, Retention, Status, Stop},
    };
    let pool = &c.env.env.pool;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let hot: Value =
        sqlx::query_scalar("SELECT state FROM profiled_authority_hot WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    let mut hot: HotState = serde_json::from_value(hot).unwrap();
    hot.status = Status::Finished;
    hot.stop = Stop::Stopped {
        receipt: art("synthetic-stop", "stop"),
    };
    hot.retention = Retention::Retained {
        receipt: art("synthetic-retained", "retained"),
    };
    hot.effects = Effects::Quiescent {
        receipt: art("synthetic-effects", "effects"),
    };
    sqlx::query("UPDATE profiled_authority_hot SET state=$2 WHERE attempt_id=$1")
        .bind(attempt)
        .bind(json!(hot))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}
/// [`fail`], then B4's own release of the attempt's task claim. When a budget
/// holds the task B4 releases nothing; the release is then synthetic too, so
/// the node (whose synthetic stop frees no compute) can poll again.
pub async fn fail_and_release(c: &Case, attempt: Uuid) {
    use aq_server::profiled_execution::replacement::{self, Assessment};
    fail(c, attempt).await;
    let pool = &c.env.env.pool;
    let state = &c.env.env.state;
    let task = c.env.lineage.task_id;
    let now = (state.clock)().timestamp_millis() as u64;
    let assessed = replacement::assess_task(state, task, now).await.unwrap();
    match assessed {
        Assessment::Replace(r) => replacement::release(state, task, &r).await.unwrap(),
        Assessment::Blocked(code) if aq_machine_control::holds::is_budget_hold(code) => {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SET LOCAL session_replication_role=replica")
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query("INSERT INTO profiled_replacement_releases(attempt_id,task_id,reason,stop_receipt_digest,retained_source_receipt_digest,effect_reconciliation_receipt_digest,attempts_started,recorded_at_ms) VALUES($1,$2,'failed_attempt_replacement',$3,$4,$5,1,$6)")
                .bind(attempt)
                .bind(task)
                .bind(art("synthetic-stop", "stop").digest.as_str())
                .bind(art("synthetic-retained", "retained").digest.as_str())
                .bind(art("synthetic-effects", "effects").digest.as_str())
                .bind(now as i64)
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query("UPDATE execution_attempts SET holds_task=FALSE WHERE attempt_id=$1")
                .bind(attempt)
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        _ => panic!("the failed attempt is replaceable: {assessed:?}"),
    }
}
pub async fn post(
    state: &AppState,
    credential: &str,
    path: &str,
    bytes: Vec<u8>,
) -> axum::response::Response {
    aq_server::build_worker_router(state.clone())
        .oneshot(
            axum::http::Request::post(path)
                .header("authorization", format!("Bearer {credential}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(bytes))
                .unwrap(),
        )
        .await
        .unwrap()
}
/// `post`, repeated while the server answers a retryable 503 (it did nothing
/// and says to try again). Every route it is used for replays an exact retry.
pub async fn post_retrying(
    state: &AppState,
    credential: &str,
    path: &str,
    bytes: Vec<u8>,
) -> axum::response::Response {
    loop {
        let response = post(state, credential, path, bytes.clone()).await;
        if response.status() != axum::http::StatusCode::SERVICE_UNAVAILABLE {
            return response;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}
// The source reader checks every member of the simulated Git installation.
fn create_git_directory(path: &std::path::Path) {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
}

/// Import the test worker's bundle into the central fixture's real Git store.
async fn import_checkpoint(root: &std::path::Path, request: &Value, installation: Uuid) -> Value {
    use aq_delivery::source_transport::GitManifest;
    let handle = request["params"]["artifact_handle"].as_str().unwrap();
    let repository = request["repository_id"].as_str().unwrap();
    let incoming = root.join("artifacts/incoming").join(handle);
    let manifest: GitManifest =
        serde_json::from_slice(&std::fs::read(incoming.join("manifest.json")).unwrap()).unwrap();
    let reference = format!("refs/aq-git/transfers/{handle}");
    let output = tokio::process::Command::new("git")
        .arg("--git-dir")
        .arg(root.join("git-http-repositories").join(repository))
        .args(["fetch", "--no-tags", "--no-write-fetch-head"])
        .arg(incoming.join("objects.bundle"))
        .arg(format!("{reference}:{reference}"))
        .output()
        .await
        .unwrap();
    if !output.status.success() {
        return json!({"refused":{"code":"invalid_bundle","message":"fixture Git rejected bundle","retry":"never"}});
    }
    let canonical = serde_json::to_vec(&manifest).unwrap();
    json!({"repository_id":repository,"binding_generation":manifest.binding_generation,
        "transfer_id":handle,"retention_handle":handle,"source":manifest.source,
        "manifest_digest":Digest::of(&canonical),"receiver_installation_id":installation,
        "retention_state":"active","historical":false})
}

fn write_git_file(path: std::path::PathBuf, bytes: impl AsRef<[u8]>) {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    file.write_all(bytes.as_ref()).unwrap();
}

pub async fn poll(c: &Case) -> (axum::http::StatusCode, Value) {
    let r = post(
        &c.env.env.state,
        &c.env.env.credential,
        "/v1/worker/profiled/poll",
        serde_json::to_vec(&c.request).unwrap(),
    )
    .await;
    let status = r.status();
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}
/// Waits until the node's slot-1 offer assembler is idle. A poll waits only 750 ms
/// for offer assembly (`producer::workflow::poll`); on a loaded runner it answers
/// the empty page while the assembly goes on in the background, and what the
/// assembly records (a counted refusal, a hold, a wait) lands only when it ends.
/// Until then the slot is taken, so a further poll starts no assembly of its own.
/// A test that reads such a record after a poll, or counts polls, waits here first.
pub async fn assembled(c: &Case) {
    assembled_in_slot(c, 1).await;
}

pub async fn assembled_in_slot(c: &Case, slot: u32) {
    while aq_machine_control::offer_assembly::enter(c.env.env.node, slot).is_none() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}
/// Polls until the first offer arrives, as a worker does. A poll waits only
/// 750 ms for offer assembly (`producer::workflow::poll`); slower assembly
/// (a loaded CI runner) continues in the background and a later poll
/// redelivers its published offer. Returns the last reply: a terminal status,
/// or the first page with an offer. There is no elapsed-time assertion.
pub async fn poll_offered(c: &Case) -> (axum::http::StatusCode, Value) {
    loop {
        let (status, body) = poll(c).await;
        let offered = body["body"]["offers"]
            .as_array()
            .is_some_and(|o| !o.is_empty());
        if (status != 200 && status != 503) || offered {
            return (status, body);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}
/// Actual mounted publication, not a helper-inserted execution grant or wrapper.
pub async fn published() -> (Case, aq_admission::startup::NativeOffer) {
    let c = setup().await;
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(mut page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    page.validate_for(&c.request).unwrap();
    assert_eq!(page.offers.len(), 1);
    (c, page.offers.remove(0))
}
/// Accepts `offer` and builds its exact `Prepare` (full artifact and material
/// receipts). The case clock is then fixed one millisecond after the plan's
/// server time; the returned counter moves it.
pub async fn prepare_request(
    case: &mut Case,
    offer: &aq_admission::startup::NativeOffer,
) -> (
    aq_admission::transport::Accept,
    aq_admission::transport::PreparationPlan,
    aq_admission::transport::Prepare,
    Arc<std::sync::atomic::AtomicI64>,
) {
    use aq_admission::{MaterialReceipt, Text, transport::ArtifactReceipt};
    let accepted = acceptance(case, offer);
    let plan = accept(case, &accepted).await.original;
    let clock = Arc::new(std::sync::atomic::AtomicI64::new(
        plan.clock.server_time_ms as i64 + 1,
    ));
    let at = clock.clone();
    case.env.env.state.clock = Arc::new(move || {
        chrono::DateTime::from_timestamp_millis(at.load(Ordering::SeqCst)).unwrap()
    });
    let mut artifacts = offer
        .offered
        .artifacts
        .iter()
        .map(|a| ArtifactReceipt {
            artifact: a.artifact.clone(),
            bytes: a.bytes,
            digest: a.artifact.digest.clone(),
        })
        .collect::<Vec<_>>();
    let transfer: Value =
        sqlx::query_scalar("SELECT manifest FROM source_bases WHERE attempt_id=$1")
            .bind(plan.binding.attempt_id)
            .fetch_one(&case.env.env.pool)
            .await
            .unwrap();
    let transfer: aq_worker_protocol::TransferManifest = serde_json::from_value(transfer).unwrap();
    for (name, hash, bytes) in [
        (
            "manifest",
            transfer.manifest_digest.as_str(),
            transfer.manifest_bytes,
        ),
        (
            "bundle",
            transfer.bundle_digest.as_deref().unwrap(),
            transfer.bundle_bytes,
        ),
    ] {
        let digest: Digest = serde_json::from_value(json!(hash)).unwrap();
        artifacts.push(ArtifactReceipt {
            artifact: ArtifactRef {
                id: Text::new(format!("aq.source-{name}/{}", transfer.transfer_id)).unwrap(),
                version: Text::new("1").unwrap(),
                digest: digest.clone(),
            },
            bytes,
            digest,
        });
    }
    let materials = plan
        .materials
        .iter()
        .map(|l| MaterialReceipt {
            schema_version: 1,
            operation_id: Uuid::new_v4(),
            lease_id: l.lease_id,
            binding: l.binding.clone(),
            material_digest: l.material_digest.clone(),
            private_binding: ArtifactRef {
                id: Text::new(format!("aq.private-material/{}", l.lease_id)).unwrap(),
                version: Text::new("1").unwrap(),
                digest: Digest::of(
                    b"synthetic opaque installer record: no physical worker qualification",
                ),
            },
            received_at_ms: plan.clock.server_time_ms,
        })
        .collect();
    let request = aq_admission::transport::Prepare {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        identity: accepted.identity.clone(),
        binding: plan.binding.clone(),
        reservation: plan.reservation.clone(),
        guardian_id: plan.guardian_id,
        launch_id: plan.launch_id,
        journal_revision: accepted.journal_revision + 1,
        journal_digest: Digest::of(b"synthetic durable Prepared intent"),
        artifacts,
        materials,
    };
    TransportDocument::Prepare(request.clone())
        .validate()
        .unwrap();
    (accepted, plan, request, clock)
}
pub fn acceptance(
    c: &Case,
    native: &aq_admission::startup::NativeOffer,
) -> aq_admission::transport::Accept {
    aq_admission::transport::Accept {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        identity: c.request.identity.clone(),
        acceptance: aq_session_protocol::ProfiledAcceptance {
            binding: native.offered.offer.binding.clone(),
            advertised_capabilities: native.offered.offer.required_capabilities.clone(),
        },
        reservation: aq_admission::transport::NoLaunchReservation {
            reservation_id: Uuid::new_v4(),
            reservation_operation_id: Uuid::new_v4(),
            reservation_journal_digest: Digest::of(
                b"synthetic durable no-launch reservation; no physical host qualification",
            ),
        },
        guardian_id: Uuid::new_v4(),
        launch_id: Uuid::new_v4(),
        journal_revision: 1,
        journal_digest: Digest::of(b"synthetic reserved owner journal"),
        reservation_remaining_ms: 10000,
    }
}
pub async fn accept(
    c: &Case,
    request: &aq_admission::transport::Accept,
) -> aq_admission::control::PreparationDelivery {
    let nonce = Uuid::new_v4();
    let response = aq_server::build_worker_router(c.env.env.state.clone())
        .oneshot(
            axum::http::Request::post("/v1/worker/profiled/accept")
                .header("authorization", format!("Bearer {}", c.env.env.credential))
                .header("content-type", "application/json")
                .header("aq-delivery-nonce", nonce.to_string())
                .body(axum::body::Body::from(serde_json::to_vec(request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let ControlReply::Preparation(delivery) = decode_reply(&bytes).unwrap() else {
        panic!()
    };
    delivery.validate_for(request, nonce).unwrap();
    delivery
}
