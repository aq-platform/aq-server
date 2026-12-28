//! Task f3941b27: a retained result whose publication stayed indeterminate,
//! while its exact original head is already an ancestor of the published main.
//! The owner receipt (`delivery/ancestry`) carries CI on that exact main SHA;
//! the server checks ancestry and reverts through aq-git reads (a scripted
//! peer here, serving real `git diff` output), records delivery once and lets
//! the policy decide.
use super::*;
#[path = "delivered_ancestry/followthrough.rs"]
mod followthrough;
use aq_delivery::main_sync::{self, MainSync};
use aq_server::profiled_execution::{
    human_results, replacement, settlement::publication::ancestry as observed,
};
use std::collections::HashMap;
use tower::ServiceExt;

#[path = "delivered_ancestry/managed_overlap.rs"]
mod managed_overlap;
#[path = "delivered_ancestry/over_limit.rs"]
mod over_limit;
#[path = "delivered_ancestry/retained.rs"]
mod retained;
#[path = "delivered_ancestry/reviewed_correction.rs"]
mod reviewed_correction;

#[path = "delivered_ancestry/alternate_integration.rs"]
mod alternate_integration;
#[path = "delivered_ancestry/independent_delivery.rs"]
mod independent_delivery;

const MAIN: &str = "5555555555555555555555555555555555555555";

type History = (Vec<u8>, Vec<u8>);

/// A scratch Git repository: the patches served below are real `git diff
/// --binary --full-index` output between its commits.
struct Repo(tempfile::TempDir);
impl Repo {
    fn new() -> Self {
        let repo = Self(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "--initial-branch=main"]);
        repo
    }
    fn git(&self, args: &[&str]) -> Vec<u8> {
        let out = self.command(args).output().unwrap();
        assert!(out.status.success(), "{args:?}");
        out.stdout
    }
    fn command(&self, args: &[&str]) -> std::process::Command {
        let mut cmd = std::process::Command::new("git");
        cmd.current_dir(self.0.path())
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.test");
        cmd
    }
    fn oid(&self, revision: &str) -> String {
        String::from_utf8(self.git(&["rev-parse", revision]))
            .unwrap()
            .trim()
            .into()
    }
    fn write(&self, name: &str, content: &str) -> &Self {
        std::fs::write(self.0.path().join(name), content).unwrap();
        self
    }
    fn mode(&self, name: &str, mode: u32) -> &Self {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(self.0.path().join(name), permissions).unwrap();
        self
    }
    fn commit(&self) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "fixture"]);
        self.oid("HEAD")
    }
    /// (the original change `base..head`, the later history `head..main`).
    fn history(&self, base: &str, head: &str, main: &str) -> History {
        let diff = |a: &str, b: &str| self.git(&["diff", "--binary", "--full-index", a, b]);
        (diff(base, head), diff(head, main))
    }
}

/// Review case 1: the original changes `f`; main later moves the unrelated
/// `g` onto `f`'s pre-change blob. The change is intact.
fn intact() -> History {
    let repo = Repo::new();
    let base = repo.write("f", "old\n").write("g", "new\n").commit();
    let head = repo.write("f", "new\n").commit();
    let main = repo.write("g", "old\n").commit();
    repo.history(&base, &head, &main)
}
/// Review case 2: the original makes `f` executable; main restores 0644.
fn mode_reverted() -> History {
    let repo = Repo::new();
    let base = repo.write("f", "x\n").mode("f", 0o644).commit();
    let head = repo.mode("f", 0o755).commit();
    let main = repo.mode("f", 0o644).commit();
    repo.history(&base, &head, &main)
}
/// The original's edit of `f` is reverted, then `f` is edited differently.
fn reverted_then_edited() -> History {
    let repo = Repo::new();
    let base = repo.write("f", "a\n").commit();
    let head = repo.write("f", "b\n").commit();
    repo.write("f", "a\n").commit();
    let main = repo.write("f", "c\n").commit();
    repo.history(&base, &head, &main)
}

fn disjoint_document_edits() -> [History; 2] {
    let repo = Repo::new();
    let document: String = (1..=17).map(|line| format!("Line {line}\n")).collect();
    let first_edit = |doc: &str| doc.replace("Line 13\n", "First edit\n");
    let second_edit = |doc: &str| {
        format!(
            "New heading\n{}Append one\nAppend two\nAppend three\nAppend four\nAppend five\nAppend six\n",
            doc.replace("Line 15\n", "Second edit\n")
        )
    };
    let base = repo.write("f", &document).commit();
    let combined = first_edit(&second_edit(&document));
    [first_edit(&document), second_edit(&document)].map(|first| {
        repo.git(&["reset", "--hard", &base]);
        let head = repo.write("f", &first).commit();
        let main = repo.write("f", &combined).commit();
        repo.history(&base, &head, &main)
    })
}

fn same_file_holds() -> impl Iterator<Item = (History, &'static str, Value)> {
    let repo = Repo::new();
    let base = repo
        .write("f", "alpha\nbravo\ncharlie\ndelta\necho\n")
        .mode("f", 0o644)
        .commit();
    let head = repo
        .write("f", "alpha\nBRAVO\ncharlie\ndelta\necho\n")
        .commit();
    let disjoint = "alpha\nBRAVO\ncharlie\ndelta\nECHO\n";
    let main = repo.write("f", disjoint).commit();
    let (original, later) = repo.history(&base, &head, &main);
    let mut malformed = later.clone();
    let context = b" charlie\n";
    let position = malformed
        .windows(context.len())
        .position(|line| line == context)
        .unwrap();
    malformed[position + 1] = b'C';
    let mut truncated = later;
    let body = truncated
        .windows(4)
        .position(|line| line == b"--- ")
        .unwrap();
    truncated.truncate(body);

    let overlap = repo
        .write("f", "alpha\nother\ncharlie\ndelta\necho\n")
        .commit();
    let boundary = repo
        .write("f", "alpha\nBRAVO\nnew\ncharlie\ndelta\necho\n")
        .commit();
    let binary = repo.write("f", "\0binary\0").commit();
    let mode = repo.write("f", disjoint).mode("f", 0o755).commit();
    repo.git(&["reset", "--hard", &head]);
    let reverted = repo
        .write("f", "alpha\nbravo\ncharlie\ndelta\necho\n")
        .commit();
    repo.git(&["reset", "--hard", &head]);
    repo.git(&["mv", "f", "moved"]);
    let renamed = repo.commit();
    let conflict = "the same file changed again later";
    [
        (repo.history(&base, &head, &overlap), conflict),
        (repo.history(&base, &head, &boundary), conflict),
        (repo.history(&base, &head, &binary), conflict),
        (repo.history(&base, &head, &mode), conflict),
        (
            repo.history(&base, &head, &renamed),
            "a changed file was deleted or moved later",
        ),
        (
            (original.clone(), malformed),
            "the hunks disagree on lines in the original head",
        ),
        ((original, truncated), "malformed regular file patch"),
    ]
    .into_iter()
    .map(|(history, why)| {
        (
            history,
            observed::UNVERIFIABLE,
            json!({"path":"f","why":why}),
        )
    })
    .chain([(
        repo.history(&base, &head, &reverted),
        observed::REVERTED,
        json!({"path":"f"}),
    )])
}

/// Patch bytes by (base, target) commit.
type Patches = HashMap<(String, String), Vec<u8>>;
/// Path-scoped patches by (base, target) commit: the exact path selection
/// `diff.patch.paths` must name, and the bytes it serves for it.
type PathPatches = HashMap<(String, String), (Vec<String>, Vec<u8>)>;

/// Scripted central aq-git: reads only. Every request is kept, so a test can
/// prove nothing was published.
struct Git {
    repo: Arc<Mutex<Option<Repo>>>,
    followed: Arc<Mutex<Option<Followed>>>,
    contains: Arc<AtomicBool>,
    ancestry: Arc<Mutex<HashMap<(String, String), bool>>>,
    patches: Arc<Mutex<Patches>>,
    patch_refusals: Arc<Mutex<HashMap<(String, String), &'static str>>>,
    /// Served only while not empty; `capabilities` then lists `diff.patch.paths`.
    path_patches: Arc<Mutex<PathPatches>>,
    path_reads: Arc<Mutex<HashMap<(String, String), Value>>>,
    /// `inspect` answers for fixture commits outside a scratch repository:
    /// each commit's ordered parents (task 2c5918f3).
    parents: Arc<Mutex<HashMap<String, Vec<String>>>>,
    /// When set, `diff` lists and `diff.patch.paths` serves path-scoped
    /// patches from a scratch repository (task 2c5918f3).
    scoped: Arc<Mutex<Option<Scoped>>>,
    retained_heads: Arc<Mutex<HashMap<Uuid, String>>>,
    requests: Arc<Mutex<Vec<Value>>>,
    pause_contains: Arc<Mutex<Option<Arc<GitPause>>>>,
}
/// A scratch repository standing in for central aq-git's path-scoped reads:
/// `commits` maps each fixture object ID to the scratch commit it stands for.
struct Scoped {
    repo: Repo,
    commits: HashMap<String, String>,
}
impl Scoped {
    fn diff(&self, p: &Value, extra: &[&str]) -> Vec<u8> {
        let commit = |key: &str| self.commits[p[key]["hex"].as_str().unwrap()].clone();
        let (base, target) = (commit("base"), commit("target"));
        let mut args = vec!["--literal-pathspecs", "diff"];
        args.extend_from_slice(extra);
        args.extend([base.as_str(), target.as_str(), "--"]);
        let paths: Vec<String> = p["paths"]
            .as_array()
            .map(|paths| {
                paths
                    .iter()
                    .map(|path| {
                        let bytes = hex::decode(path["value"].as_str().unwrap()).unwrap();
                        String::from_utf8(bytes).unwrap()
                    })
                    .collect()
            })
            .unwrap_or_default();
        args.extend(paths.iter().map(String::as_str));
        self.repo.git(&args)
    }
}
struct Followed {
    scope: main_sync::Scope,
    remote: std::path::PathBuf,
    time: Arc<std::sync::atomic::AtomicI64>,
    available: bool,
    pause: Option<Arc<GitPause>>,
}
#[derive(Default)]
struct GitPause {
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}
impl Git {
    fn start(socket: &std::path::Path) -> Self {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let git = Self {
            repo: Arc::default(),
            followed: Arc::default(),
            contains: Arc::new(AtomicBool::new(true)),
            ancestry: Arc::default(),
            patches: Arc::default(),
            patch_refusals: Arc::default(),
            path_patches: Arc::default(),
            path_reads: Arc::default(),
            parents: Arc::default(),
            scoped: Arc::default(),
            retained_heads: Arc::default(),
            requests: Arc::default(),
            pause_contains: Arc::default(),
        };
        let (contains, patches, requests) = (
            git.contains.clone(),
            git.patches.clone(),
            git.requests.clone(),
        );
        let path_reads = git.path_reads.clone();
        let parents = git.parents.clone();
        let scoped = git.scoped.clone();
        let patch_refusals = git.patch_refusals.clone();
        let path_patches = git.path_patches.clone();
        let retained_heads = git.retained_heads.clone();
        let repo = git.repo.clone();
        let followed = git.followed.clone();
        let ancestry = git.ancestry.clone();
        let pause_contains = git.pause_contains.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let p = &req["params"];
                let op = req["operation"].as_str().unwrap();
                requests.lock().unwrap().push(req.clone());
                let missing = |code: &str| {
                    json!({"protocol_version":1,"request_id":req["request_id"],
                    "ok":false,"error":{"code":code,"details":{}}})
                };
                let result = match op {
                    // A no-change verifier can leave the task branch absent.
                    "ref.show" => json!({"ref":p["ref"],"oid":null}),
                    "repo.retain_ref" => {
                        let (scope, remote, time, available, pause) = {
                            let mut followed = followed.lock().unwrap();
                            let followed = followed.as_mut().expect("configured followed ref");
                            (
                                followed.scope.clone(),
                                followed.remote.clone(),
                                followed.time.clone(),
                                followed.available,
                                followed.pause.take(),
                            )
                        };
                        assert_eq!(req["repository_id"], json!(scope.repository_id));
                        assert_eq!(req["expected_binding_generation"], scope.binding_generation);
                        assert_eq!(p["ref"], scope.reference);
                        if let Some(pause) = pause {
                            pause.entered.notify_one();
                            pause.resume.notified().await;
                        }
                        if !available {
                            reader
                                .get_mut()
                                .write_all(
                                    format!("{}\n", missing("remote_unavailable")).as_bytes(),
                                )
                                .await
                                .unwrap();
                            continue;
                        }
                        let repo = repo.lock().unwrap();
                        let repo = repo.as_ref().unwrap();
                        repo.git(&[
                            "fetch",
                            "-q",
                            "--no-tags",
                            remote.to_str().unwrap(),
                            &scope.reference,
                        ]);
                        let head = repo.oid("FETCH_HEAD");
                        repo.git(&["update-ref", &scope.reference, &head]);
                        let handle = req["operation_id"].as_str().unwrap();
                        repo.git(&[
                            "update-ref",
                            &format!("refs/aq-git/retained/{handle}"),
                            &head,
                        ]);
                        json!({"ref":scope.reference,"head":{"algorithm":"sha1","hex":head},
                            "retention_handle":handle,"synced_at_ms":time.load(Ordering::SeqCst)})
                    }
                    "capabilities"
                        if scoped.lock().unwrap().is_some()
                            || !path_patches.lock().unwrap().is_empty() =>
                    {
                        json!({"operations":["contains","diff.patch","diff.patch.paths","diff","tree"],
                            "limits":{"diff_patch_bytes":4194304,"diff_patch_max_paths":4096,"diff_patch_path_bytes":1048576}})
                    }
                    "capabilities" => {
                        json!({"operations":["contains","diff.patch","diff","tree"],"limits":{"diff_patch_bytes":4194304}})
                    }
                    "diff"
                        if scoped.lock().unwrap().is_some()
                            && !path_reads
                                .lock()
                                .unwrap()
                                .contains_key(&(op.to_string(), p.to_string())) =>
                    {
                        let scoped = scoped.lock().unwrap();
                        let listed = scoped
                            .as_ref()
                            .unwrap()
                            .diff(p, &["--no-renames", "--name-status", "-z"]);
                        let fields: Vec<&[u8]> = listed
                            .split(|b| *b == 0)
                            .filter(|f| !f.is_empty())
                            .collect();
                        let entries: Vec<Value> = fields
                            .chunks(2)
                            .map(|row| {
                                json!({"status":String::from_utf8_lossy(row[0]),
                                "path":{"encoding":"hex","value":hex::encode(row[1])}})
                            })
                            .collect();
                        json!({"truncated":false,"entries":entries})
                    }
                    "diff.patch.paths"
                        if path_patches.lock().unwrap().contains_key(&(
                            p["base"]["hex"].as_str().unwrap().to_owned(),
                            p["target"]["hex"].as_str().unwrap().to_owned(),
                        )) =>
                    {
                        let key = (
                            p["base"]["hex"].as_str().unwrap().to_owned(),
                            p["target"]["hex"].as_str().unwrap().to_owned(),
                        );
                        let named: Vec<String> = p["paths"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|path| {
                                assert_eq!(path["encoding"], "hex");
                                let raw = hex::decode(path["value"].as_str().unwrap()).unwrap();
                                String::from_utf8(raw).unwrap()
                            })
                            .collect();
                        let (expected, bytes) = path_patches.lock().unwrap()[&key].clone();
                        assert_eq!(named, expected, "the exact original path selection");
                        json!({"format":"git_diff_binary_full_index_v1","base":p["base"],"target":p["target"],
                            "repository_id":req["repository_id"],
                            "binding_generation":req["expected_binding_generation"],
                            "selection_sha256":p["selection_sha256"],
                            "size":bytes.len(),"sha256":Digest::of(&bytes).as_str(),
                            "patch":{"encoding":"base64","value":base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes)}})
                    }
                    "diff.patch.paths" => {
                        let bytes = {
                            let scoped = scoped.lock().unwrap();
                            scoped
                                .as_ref()
                                .unwrap()
                                .diff(p, &["--binary", "--full-index"])
                        };
                        if bytes.len() > 4194304 {
                            let reply = json!({"protocol_version":1,"request_id":req["request_id"],"ok":false,"error":{"code":"limit_exceeded","details":{"limit":4194304}}});
                            reader
                                .get_mut()
                                .write_all(format!("{reply}\n").as_bytes())
                                .await
                                .unwrap();
                            continue;
                        }
                        json!({"format":"git_diff_binary_full_index_v1","base":p["base"],"target":p["target"],
                            "size":bytes.len(),"sha256":Digest::of(&bytes).as_str(),
                            "repository_id":req["repository_id"],"binding_generation":req["expected_binding_generation"],
                            "selection_sha256":p["selection_sha256"],
                            "patch":{"encoding":"base64","value":base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes)}})
                    }
                    "contains" => {
                        let pause = pause_contains.lock().unwrap().take();
                        if let Some(pause) = pause {
                            pause.entered.notify_one();
                            pause.resume.notified().await;
                        }
                        let repo = repo.lock().unwrap();
                        let contains = repo.as_ref().map_or_else(
                            || {
                                ancestry
                                    .lock()
                                    .unwrap()
                                    .get(&(
                                        p["ancestor"]["hex"].as_str().unwrap().to_owned(),
                                        p["descendant"]["hex"].as_str().unwrap().to_owned(),
                                    ))
                                    .copied()
                                    .unwrap_or_else(|| contains.load(Ordering::SeqCst))
                            },
                            |repo| {
                                let status = repo
                                    .command(&[
                                        "merge-base",
                                        "--is-ancestor",
                                        p["ancestor"]["hex"].as_str().unwrap(),
                                        p["descendant"]["hex"].as_str().unwrap(),
                                    ])
                                    .status()
                                    .unwrap();
                                assert!(matches!(status.code(), Some(0 | 1)));
                                status.success()
                            },
                        );
                        json!({"contains":contains,"semantics":"strict_commit_ancestry_v1"})
                    }
                    "retention.inspect" => {
                        let handle: Uuid = serde_json::from_value(p["handle_id"].clone()).unwrap();
                        let heads = retained_heads.lock().unwrap();
                        let refs = heads.get(&handle).map(|head| {
                            json!([{"name":format!("refs/aq-git/retained/{handle}"),"oid":head}])
                        });
                        json!({"version":1,"id":handle,"repository_id":req["repository_id"],
                            "binding_generation":req["expected_binding_generation"],"generation":1,
                            "state":"active","refs":refs,"release_operation":null,"release_reason":null})
                    }
                    "inspect"
                        if parents
                            .lock()
                            .unwrap()
                            .contains_key(p["oid"]["hex"].as_str().unwrap()) =>
                    {
                        let typed = |hex: &str| json!({"algorithm":"sha1","hex":hex});
                        let of = parents.lock().unwrap()[p["oid"]["hex"].as_str().unwrap()].clone();
                        let of: Vec<Value> = of.iter().map(|hex| typed(hex)).collect();
                        json!({"oid":p["oid"],"tree":typed(&"7".repeat(40)),"parents":of})
                    }
                    "inspect" => {
                        let repo = repo.lock().unwrap();
                        let repo = repo.as_ref().unwrap();
                        let head = p["oid"]["hex"].as_str().unwrap();
                        let typed = |hex: String| json!({"algorithm":"sha1","hex":hex});
                        json!({"oid":p["oid"],"tree":typed(repo.oid(&format!("{head}^{{tree}}"))),
                            "parents":[typed(repo.oid(&format!("{head}^")))]})
                    }
                    op @ ("diff" | "tree") => path_reads
                        .lock()
                        .unwrap()
                        .get(&(op.to_string(), p.to_string()))
                        .cloned()
                        .unwrap_or_else(|| json!({"truncated":true})),
                    "diff.patch" => {
                        let key = (
                            p["base"]["hex"].as_str().unwrap().to_owned(),
                            p["target"]["hex"].as_str().unwrap().to_owned(),
                        );
                        let refusal = patch_refusals.lock().unwrap().get(&key).copied();
                        if let Some(code) = refusal {
                            let reply = missing(code);
                            reader
                                .get_mut()
                                .write_all(format!("{reply}\n").as_bytes())
                                .await
                                .unwrap();
                            continue;
                        }
                        let bytes = patches.lock().unwrap().get(&key).cloned().or_else(|| {
                            repo.lock().unwrap().as_ref().map(|repo| {
                                repo.git(&["diff", "--binary", "--full-index", &key.0, &key.1])
                            })
                        });
                        let Some(bytes) = bytes else {
                            reader
                                .get_mut()
                                .write_all(
                                    format!("{}\n", missing("object_unavailable")).as_bytes(),
                                )
                                .await
                                .unwrap();
                            continue;
                        };

                        if bytes.len() > 4194304 {
                            let reply = json!({"protocol_version":1,"request_id":req["request_id"],"ok":false,"error":{"code":"limit_exceeded","details":{"limit":4194304}}});
                            reader
                                .get_mut()
                                .write_all(format!("{reply}\n").as_bytes())
                                .await
                                .unwrap();
                            continue;
                        }
                        json!({"format":"git_diff_binary_full_index_v1","base":p["base"],"target":p["target"],
                            "size":bytes.len(),"sha256":Digest::of(&bytes).as_str(),
                            "patch":{"encoding":"base64","value":base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes)}})
                    }
                    other => panic!("unexpected aq-git operation {other}"),
                };
                let mut reply = json!({"protocol_version":1,"request_id":req["request_id"],"ok":true,"result":result});
                if op == "repo.retain_ref" {
                    reply["operation_id"] = req["operation_id"].clone();
                }
                let stream = reader.get_mut();
                stream
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        git
    }
    fn operations(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .map(|r| r["operation"].as_str().unwrap().to_owned())
            .collect()
    }
}

struct Held {
    env: AutoEnv,
    git: Git,
    base: String,
    /// The exact retained result head the receipt names.
    head: String,
    _dir: tempfile::TempDir,
}

/// A D3 result accepted on every gate but delivery, whose publication is
/// indeterminate; main has been synced at [`MAIN`].
async fn held(human: bool) -> Held {
    let env = if human {
        Box::pin(human_gated()).await
    } else {
        // A replaceable lineage, as the local-integration recovery tests seed it.
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../../../protocol/agent-access/v1/fixtures/mutation-delivery.json"
        ))
        .unwrap();
        let mut profile = fixture["proposal_profiles"][0]["profile"].clone();
        profile["capabilities"] = json!(["read.get", "read.context"]);
        let setup = ReportSetup {
            graph_profile: Some(profile.clone()),
            ..ReportSetup::default()
        };
        let env = Box::pin(auto_env_source(
            "required",
            axum::http::StatusCode::OK,
            setup,
        ))
        .await;
        super::replacement::seed_agent_binding(&env, &profile).await;
        let pool = env.f.db.pool().await;
        super::replacement::seed_native_offer_clock(&pool, env.report.binding.attempt_id).await;
        let (checkpoint, validator) = (env.checkpoint.clone(), env.validator.clone());
        let source = CheckedSource {
            id: env.source,
            checkpoint: &checkpoint,
        };
        env.check(source, &validator, "passed").await;
        env.delivery("indeterminate").await;
        env.assert_not_completed(
            &env.settle().await,
            AutoDisposition::Held,
            "delivery_indeterminate",
        )
        .await;
        env
    };
    if human {
        env.delivery("indeterminate").await;
    }
    let head = env.checkpoint.clone();
    Box::pin(synced(env, head)).await
}

/// Main synced at [`MAIN`] for the result's repository, served by a scripted
/// aq-git.
async fn synced(mut env: AutoEnv, head: String) -> Held {
    let pool = env.f.db.pool().await;
    let admitted = admitted(&env).await;
    sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{publication}',$2) WHERE project_id=$1")
        .bind(admitted.project_id)
        .bind(json!({"mode":"fast_forward","target":"refs/heads/main"}))
        .execute(&pool).await.unwrap();
    let synced = MainSync {
        schema_version: 1,
        project_id: admitted.project_id,
        repository_id: admitted.repository_id,
        binding_generation: admitted.repository_binding_generation,
        reference: "refs/heads/main".into(),
        head: MAIN.into(),
        retention_handle: Uuid::new_v4(),
        synced_at_ms: NOW,
    };
    main_sync::record(&pool, &synced, NOW).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("git.sock");
    let git = Git::start(&socket);
    env.f.state.source_retention = Some(Arc::new(
        aq_server::source_retention::Runtime::new(
            aq_server::source_retention::SourceRetentionConfig {
                keep_per_task: 2,
                max_age: 30 * 86400,
                staging_root: dir.path().join("staging"),
                git_root: dir.path().join("git"),
                git_socket: socket,
                bulk_concurrency: 2,
                incomplete_ttl_secs: 60,
                git_deadline_ms: 30_000,
            },
        )
        .unwrap(),
    ));
    let base = admitted.resolved_object.hex;
    Held {
        env,
        git,
        base,
        head,
        _dir: dir,
    }
}

/// A result behind the owner's human review gate (no D3 policy actor).
async fn human_gated() -> AutoEnv {
    let (mut f, _, mut report) = Box::pin(prepare_on_checks(
        fixture().await,
        true,
        true,
        None,
        false,
        Some(settlement_owner39::policy()),
        false,
        Some((vec![], true)),
    ))
    .await;
    let source = Uuid::new_v4();
    report.source_receipt_ids.push(source);
    let auth = context(&f).await;
    results::record(&f.state, &auth, &report).await.unwrap();
    let checkpoint = retained_checkpoint(&f, &report, source, true).await;
    let version = f.profiled.offer.manifest.bindings.task_revision;
    let graph = GraphPeer::install(&mut f, version, axum::http::StatusCode::OK).await;
    AutoEnv {
        f,
        report,
        source,
        checkpoint,
        check_id: String::new(),
        validator: String::new(),
        expected_version: version,
        writes: graph.writes,
        bodies: graph.bodies,
        recovery: graph.recovery,
        _directory: graph.directory,
        _task_ref: None,
    }
}

impl Held {
    /// Serves a real Git history for the result's base, original head and
    /// [`MAIN`].
    fn history(&self, (original, later): History) {
        let head = self.head.clone();
        let mut patches = self.git.patches.lock().unwrap();
        patches.insert((self.base.clone(), head.clone()), original);
        patches.insert((head, MAIN.to_owned()), later);
    }
    fn receipt(&self, operation: Uuid, exit: i32) -> Value {
        let b = &self.env.report.binding;
        json!({"operation_id":operation,"attempt_id":b.attempt_id,
            "assignment_generation":b.assignment_generation,"original_head":self.head,
            "published_head":MAIN,"commands":[{"command":"cargo nextest run --workspace","exit_code":exit}]})
    }
    async fn observe(&self, body: Value) -> (axum::http::StatusCode, Value) {
        self.observe_as(body, None).await
    }
    async fn observe_as(
        &self,
        body: Value,
        email: Option<&str>,
    ) -> (axum::http::StatusCode, Value) {
        let env = &self.env;
        let revision: String = sqlx::query_scalar(
            "SELECT report_digest FROM profiled_result_reports WHERE report_id=$1",
        )
        .bind(env.report.report_id)
        .fetch_one(&env.f.db.pool().await)
        .await
        .unwrap();
        let path = format!(
            "/api/projects/{}/results/{}/revisions/{revision}/delivery/ancestry",
            env.f.selection.lineage.project_id, env.report.report_id
        );
        let mut request = axum::http::Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json");
        if let Some(email) = email {
            request = request.header("x-aq-dev-email", email);
        }
        let request = request
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let response = human_results::routes()
            .with_state(env.f.state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    async fn delivery_row(&self) -> (String, Value) {
        let rows = evidence_rows(&self.env).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        rows.into_iter().next().unwrap()
    }
}

#[tokio::test]
async fn an_ancestor_with_ci_on_the_published_main_settles_once() {
    for history in disjoint_document_edits() {
        Box::pin(settles_once(history)).await;
    }
}

async fn settles_once(history: History) {
    let held = Box::pin(held(false)).await;
    held.history(history);
    let env = &held.env;
    // The existing recovery paths leave it held: no replacement (fresh or
    // ordinary) is admitted, and a D1 replay neither publishes nor settles.
    let task = env.f.selection.lineage.task_id;
    let state = &env.f.state;
    for assessment in [
        replacement::fresh_predecessor(state, task, NOW)
            .await
            .unwrap(),
        replacement::assess_task(state, task, NOW).await.unwrap(),
    ] {
        assert_eq!(
            assessment.blocked(),
            Some("replacement_effects_unreconciled")
        );
    }
    let delivery = aq_delivery::DeliveryService::new(
        env.f.db.pool().await,
        &state.source_retention.as_ref().unwrap().config.git_socket,
    );
    let replayed =
        settlement::publication::deliver_then_settle(state, &delivery, env.report.report_id)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(replayed.reason.as_deref(), Some("delivery_indeterminate"));
    let operation = Uuid::new_v4();
    // The frozen binding: another head, generation or main SHA is refused.
    for (key, value) in [
        ("original_head", json!("f".repeat(40))),
        ("published_head", json!("6".repeat(40))),
        ("assignment_generation", json!(99)),
        ("attempt_id", json!(Uuid::new_v4())),
    ] {
        let mut body = held.receipt(operation, 0);
        body[key] = value;
        let (status, body) = held.observe(body).await;
        assert_eq!(status, axum::http::StatusCode::CONFLICT, "{key}: {body}");
    }
    assert!(
        held.git.operations().is_empty(),
        "refused before any Git read"
    );
    assert!(env.holds_task().await);

    let (status, body) = held.observe(held.receipt(operation, 0)).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["verdict"], "delivered");
    assert_eq!(body["settlement"]["disposition"], "confirmed", "{body}");
    let evidence = body["landing"].clone();
    assert_eq!(held.delivery_row().await.0, "indeterminate");
    assert_eq!(evidence["kind"], aq_delivery::delivered_ancestry::KIND);
    assert_eq!(evidence["published_head"], MAIN);
    assert_eq!(evidence["original_head"], env.checkpoint);
    assert_eq!(evidence["source_base"], held.base);
    assert_eq!(evidence["attempt_id"], json!(env.report.binding.attempt_id));
    assert_eq!(evidence["commands"][0]["exit_code"], 0);
    assert_eq!(
        held.delivery_row().await.1["publisher"],
        "synthetic-delivery-owner"
    );
    assert_eq!(env.writes.load(Ordering::SeqCst), 1, "one Graph completion");
    assert!(!env.holds_task().await, "the hold is released");

    // Repeated reconciliation, with the same or a new operation ID: no new
    // evidence, Git read, settlement or publication.
    let reads = held.git.operations();
    for operation in [operation, Uuid::new_v4()] {
        let (status, body) = held.observe(held.receipt(operation, 0)).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["verdict"], "delivered");
        assert_eq!(body["settlement"]["disposition"], "confirmed");
        assert_eq!(body["landing"], evidence);
    }
    assert_eq!(held.git.operations(), reads);
    assert_eq!(retained::landings(&held).await, vec![evidence]);
    assert_eq!(
        settlement::settle_after_record(&env.f.state, env.report.report_id)
            .await
            .unwrap()
            .unwrap()
            .disposition,
        AutoDisposition::Confirmed
    );
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(settlement_rows(&env.f, env.report.report_id).await, 1);
    // Reads only: ancestry, then both patches (each after its capability).
    assert_eq!(
        reads,
        [
            "contains",
            "capabilities",
            "diff.patch",
            "capabilities",
            "diff.patch"
        ],
    );
}

#[tokio::test]
async fn conflicting_or_inexact_ancestry_stays_held_with_its_reason() {
    let held = Box::pin(held(false)).await;
    let env = &held.env;
    // A later commit on main restored the original file mode (no content
    // changed, so Git prints no index line); then a revert followed by a
    // different edit of the same file, which cannot be proven delivered.
    let cases = [
        (mode_reverted(), observed::REVERTED, json!({"path":"f"})),
        (
            reverted_then_edited(),
            observed::UNVERIFIABLE,
            json!({"path":"f","why":"the same file changed again later"}),
        ),
    ];
    for (history, reason, detail) in cases.into_iter().chain(same_file_holds()) {
        held.history(history);
        for attempt in 0..2 {
            let (status, body) = held.observe(held.receipt(Uuid::new_v4(), 0)).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{attempt}: {body}");
            assert_eq!(body["verdict"], "held");
            assert_eq!(body["reason"], reason);
            assert_eq!(body["settlement"]["disposition"], "held");
            assert_eq!(body["settlement"]["reason"], "delivery_indeterminate");
        }
        let (state, evidence) = held.delivery_row().await;
        assert_eq!(state, "indeterminate");
        assert_eq!(evidence["publisher"], "synthetic-delivery-owner");
        let observation = &evidence["ancestry_observation"];
        assert_eq!(observation["reason"], reason);
        assert_eq!(observation["detail"], detail);
        assert_eq!(env.writes.load(Ordering::SeqCst), 0);
        assert!(env.holds_task().await);
    }
    env.assert_not_completed(
        &env.settle().await,
        AutoDisposition::Held,
        "delivery_indeterminate",
    )
    .await;

    // Neither red CI on main nor a head outside main's ancestry delivers.
    let (_, body) = held.observe(held.receipt(Uuid::new_v4(), 1)).await;
    assert_eq!(body["reason"], observed::CI_FAILED, "{body}");
    held.history(intact());
    held.git.contains.store(false, Ordering::SeqCst);
    let (_, body) = held.observe(held.receipt(Uuid::new_v4(), 0)).await;
    assert_eq!(body["reason"], observed::NOT_IN_MAIN, "{body}");
    assert_eq!(held.delivery_row().await.0, "indeterminate");
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    assert!(env.holds_task().await);
}

#[tokio::test]
async fn an_owner_checkpoint_gate_is_never_auto_approved() {
    let held = Box::pin(held(true)).await;
    let [_, shifted] = disjoint_document_edits();
    held.history(shifted);
    let env = &held.env;
    for _ in 0..2 {
        let (status, body) = held.observe(held.receipt(Uuid::new_v4(), 0)).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["verdict"], "delivered");
        assert!(body["settlement"].is_null(), "{body}");
    }
    // The delivery fact is recorded; the human decision is still open.
    assert_eq!(retained::landings(&held).await.len(), 1);
    assert_eq!(settlement_rows(&env.f, env.report.report_id).await, 0);
    let evaluations: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM profiled_settlement_evaluations WHERE attempt_id=$1",
    )
    .bind(env.report.binding.attempt_id)
    .fetch_one(&env.f.db.pool().await)
    .await
    .unwrap();
    assert_eq!(evaluations, 0);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0, "no Graph completion");
    assert!(env.holds_task().await, "the owner gate keeps the task");
}

/// Task b3d7a2e9: a delivery-enrolled (Git-granted) result held `result_ready`
/// with no publication operation, whose exact pushed head the owner merged
/// outside AQ. Main has been synced at [`MAIN`].
async fn granted() -> Held {
    Box::pin(granted_with(transport::ProcessOutcome::Success)).await
}

async fn granted_with(outcome: transport::ProcessOutcome) -> Held {
    Box::pin(granted_on(fixture().await, outcome)).await
}

async fn granted_on(f: Fixture, outcome: transport::ProcessOutcome) -> Held {
    Box::pin(granted_profiled(f, outcome, None)).await
}

async fn granted_profiled(
    f: Fixture,
    outcome: transport::ProcessOutcome,
    graph_profile: Option<Value>,
) -> Held {
    Box::pin(granted_report(f, outcome, graph_profile, false)).await
}

async fn granted_report(
    f: Fixture,
    outcome: transport::ProcessOutcome,
    graph_profile: Option<Value>,
    no_change: bool,
) -> Held {
    let conclusion =
        no_change.then_some("Changes: none; Checks: verification passed; Limits: none");
    Box::pin(granted_report_concluding(
        f,
        outcome,
        graph_profile,
        conclusion,
    ))
    .await
}

/// A Git-granted report. `unchanged` is the conclusion of a result that
/// pushed no source change; `None` keeps a changed result.
async fn granted_report_concluding(
    f: Fixture,
    outcome: transport::ProcessOutcome,
    graph_profile: Option<Value>,
    unchanged: Option<&str>,
) -> Held {
    let no_change = unchanged.is_some();
    let (f, _, mut report) = Box::pin(prepare_on(
        f,
        true,
        true,
        graph_profile,
        false,
        Some(default_policy("required")),
        true,
    ))
    .await;
    report.outcome = outcome;
    if let Some(conclusion) = unchanged {
        report.conclusion = Label::new(conclusion).unwrap();
    }
    let env = Box::pin(finish_auto_env(
        f,
        report,
        axum::http::StatusCode::OK,
        ReportSource::Pushed {
            changed: !no_change,
        },
    ))
    .await;
    let head: String =
        sqlx::query_scalar("SELECT head FROM delivery_pushed_results WHERE report_id=$1")
            .bind(env.report.report_id)
            .fetch_optional(&env.f.db.pool().await)
            .await
            .unwrap()
            .unwrap_or_else(|| env.checkpoint.clone());
    let held = Box::pin(synced(env, head)).await;
    let operations: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM playbook_host_operations WHERE request#>>'{result_ready,result_id}'=$1::text",
    )
    .bind(held.env.report.report_id)
    .fetch_one(&held.env.f.db.pool().await)
    .await
    .unwrap();
    assert_eq!(operations, 0, "no publication operation (ops=[])");
    assert!(held.env.holds_task().await);
    held
}

impl Held {
    async fn receipts(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM delivery_ancestry_receipts WHERE report_id=$1")
            .bind(self.env.report.report_id)
            .fetch_one(&self.env.f.db.pool().await)
            .await
            .unwrap()
    }
    async fn decision(&self) -> Option<String> {
        sqlx::query_scalar("SELECT decision FROM delivery_decisions WHERE result_id=$1")
            .bind(self.env.report.report_id)
            .fetch_optional(&self.env.f.db.pool().await)
            .await
            .unwrap()
    }
    /// The receipt is refused with `reason`, before or after the Git reads,
    /// and nothing is recorded or settled.
    async fn refused(&self, body: Value, reason: &str) {
        let (status, answer) = self.observe(body).await;
        assert_eq!(
            status,
            axum::http::StatusCode::CONFLICT,
            "{reason}: {answer}"
        );
        assert!(answer.to_string().contains(reason), "{reason}: {answer}");
        assert_eq!(self.receipts().await, 0);
        assert_eq!(self.decision().await, None);
        assert_eq!(self.env.writes.load(Ordering::SeqCst), 0);
        assert!(self.env.holds_task().await);
    }
}

#[tokio::test]
async fn a_git_granted_result_merged_outside_aq_settles_once_through_its_playbook() {
    let held = Box::pin(granted()).await;
    held.history(intact());
    let env = &held.env;
    let operation = Uuid::new_v4();
    let (status, first) = held.observe(held.receipt(operation, 0)).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{first}");
    assert_eq!(first["verdict"], "delivered");
    assert_eq!(first["operation_id"], json!(operation));
    let delivery = &first["delivery"];
    assert_eq!(delivery["kind"], aq_delivery::delivered_ancestry::KIND);
    assert_eq!(delivery["operation_id"], json!(operation));
    assert_eq!(delivery["original_head"], held.head);
    assert_eq!(delivery["published_head"], MAIN);
    assert_eq!(delivery["source_base"], held.base);
    assert_eq!(delivery["attempt_id"], json!(env.report.binding.attempt_id));
    // Settled as the playbook's work.complete settles a merged result: the
    // task completes on Graph, the claim is released and the result is decided.
    assert_eq!(first["settlement"]["settled"], "completed", "{first}");
    assert_eq!(first["settlement"]["decision"], "completed");
    assert_eq!(env.writes.load(Ordering::SeqCst), 1, "one Graph completion");
    assert!(!env.holds_task().await, "the claim is released");
    assert_eq!(
        settlement_row(&env.f, env.report.report_id).await.0,
        "confirmed"
    );
    assert_eq!(held.decision().await.as_deref(), Some("completed"));
    assert_eq!(held.receipts().await, 1);
    let reads = held.git.operations();
    assert_eq!(
        reads,
        [
            "contains",
            "capabilities",
            "diff.patch",
            "capabilities",
            "diff.patch"
        ],
        "reads only: nothing is pushed"
    );

    // The same operation ID returns the same receipt, with no read or write.
    let (status, again) = held.observe(held.receipt(operation, 0)).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{again}");
    assert_eq!(again, first);

    // A later main that also contains the head records no second delivery.
    let pool = env.f.db.pool().await;
    let later = "6".repeat(40);
    let admitted = admitted(env).await;
    let synced = MainSync {
        schema_version: 1,
        project_id: admitted.project_id,
        repository_id: admitted.repository_id,
        binding_generation: admitted.repository_binding_generation,
        reference: "refs/heads/main".into(),
        head: later.clone(),
        retention_handle: Uuid::new_v4(),
        synced_at_ms: NOW + 1,
    };
    main_sync::record(&pool, &synced, NOW + 1).await.unwrap();
    let mut other = held.receipt(Uuid::new_v4(), 0);
    other["published_head"] = json!(later);
    let (status, body) = held.observe(other).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["delivery"], first["delivery"], "the first delivery");
    assert_eq!(body["settlement"], first["settlement"]);
    // The first operation ID with another observation is refused.
    let mut reused = held.receipt(operation, 0);
    reused["published_head"] = json!(later);
    let (status, body) = held.observe(reused).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body}");

    assert_eq!(held.git.operations(), reads);
    assert_eq!(held.receipts().await, 1);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(settlement_rows(&env.f, env.report.report_id).await, 1);
}

/// Task b5e1c7a3: a supervisor that does not know the assignment generation
/// reads it with `attempt.show`. A wrong generation or attempt is refused
/// naming the expected and the supplied value, with nothing recorded; the
/// generation `attempt.show` reads settles the externally merged head and
/// releases the claim, which `attempt.show` then reports.
#[tokio::test]
async fn a_supervisor_settles_an_external_merge_with_the_generation_attempt_show_reads() {
    use aq_profiled_state::replacement_sql::inspect;
    let profile = read_only_profile();
    let held = Box::pin(granted_profiled(
        fixture().await,
        transport::ProcessOutcome::Success,
        Some(profile.clone()),
    ))
    .await;
    held.history(intact());
    let env = &held.env;
    super::replacement::seed_agent_binding(env, &profile).await;
    let attempt = env.report.binding.attempt_id;
    let pool = env.f.db.pool().await;
    let shown = || async {
        let mut conn = pool.acquire().await.unwrap();
        inspect(&mut conn, attempt, NOW + 1).await.unwrap().unwrap()
    };
    let before = shown().await;
    assert_eq!(before["holds_task"], true, "{before}");
    let generation = before["assignment_generation"].as_u64().unwrap();
    assert_eq!(generation, env.report.binding.assignment_generation);

    let wrong = generation + 1;
    let mut body = held.receipt(Uuid::new_v4(), 0);
    body["assignment_generation"] = json!(wrong);
    let expected = format!(
        "assignment_generation {wrong} is not the attempt's assignment generation {generation}"
    );
    held.refused(body, &expected).await;
    let other = Uuid::new_v4();
    let mut body = held.receipt(Uuid::new_v4(), 0);
    body["attempt_id"] = json!(other);
    let expected = format!("attempt_id {other} is not the report's attempt {attempt}");
    held.refused(body, &expected).await;
    assert!(
        held.git.operations().is_empty(),
        "refused before any Git read"
    );

    let mut body = held.receipt(Uuid::new_v4(), 0);
    body["assignment_generation"] = json!(generation);
    let (status, answer) = held.observe(body).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{answer}");
    assert_eq!(answer["verdict"], "delivered");
    assert_eq!(answer["settlement"]["settled"], "completed", "{answer}");
    assert_eq!(held.decision().await.as_deref(), Some("completed"));
    assert!(!env.holds_task().await, "the claim is released");
    let after = shown().await;
    assert_eq!(after["holds_task"], false, "{after}");
    // The delivered attempt's facts settle with it: its retention and effects
    // no longer read pending and unknown.
    assert_eq!(after["retention"]["kind"], "retained", "{after}");
    assert_eq!(after["effects"]["kind"], "quiescent", "{after}");
    assert_eq!(after["assignment_generation"], json!(generation));
}

#[tokio::test]
async fn a_git_granted_result_not_delivered_or_still_publishing_is_refused() {
    let held = Box::pin(granted()).await;
    let env = &held.env;
    // Not in main's ancestry, reverted on main, or red CI on main.
    held.history(intact());
    held.git.contains.store(false, Ordering::SeqCst);
    held.refused(held.receipt(Uuid::new_v4(), 0), observed::NOT_IN_MAIN)
        .await;
    held.git.contains.store(true, Ordering::SeqCst);
    held.history(mode_reverted());
    held.refused(held.receipt(Uuid::new_v4(), 0), observed::REVERTED)
        .await;
    held.history(reverted_then_edited());
    held.refused(held.receipt(Uuid::new_v4(), 0), observed::UNVERIFIABLE)
        .await;
    held.history(intact());
    held.refused(held.receipt(Uuid::new_v4(), 1), observed::CI_FAILED)
        .await;
    // Another head than the retained result head.
    let mut body = held.receipt(Uuid::new_v4(), 0);
    body["original_head"] = json!("f".repeat(40));
    held.refused(body, "retained result head").await;

    // A publication the playbook dispatched and is still running, then a
    // queued first publication not yet sent: refused before any Git read.
    let reads = held.git.operations();
    let pool = env.f.db.pool().await;
    let (namespace, publish) = (Uuid::new_v4(), Uuid::new_v4());
    let lineage = &env.f.selection.lineage;
    let (task, result) = (lineage.task_id, env.report.report_id);
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest) VALUES($1,1,'ancestry',$2,$3,$4,repeat('a',64),repeat('b',64))")
        .bind(namespace).bind(lineage.workspace_id).bind(lineage.project_id).bind(env.f.actor)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,created_at_ms) VALUES($1,$2,1,$3,'branch.publish',$4,0,$5,'running',$6)")
        .bind(publish).bind(namespace).bind(publish.to_string()).bind(task.to_string())
        .bind(json!({"result_ready":{"result_id":result,"attempt_id":env.report.binding.attempt_id},"result_head":held.head}))
        .bind(NOW as i64).execute(&pool).await.unwrap();
    let in_flight = observed::PUBLICATION_IN_FLIGHT;
    held.refused(held.receipt(Uuid::new_v4(), 0), in_flight)
        .await;
    sqlx::query("UPDATE playbook_host_operations SET status='refused',output='{\"reason\":\"unreachable\"}',completed_at_ms=$2 WHERE operation_id=$1")
        .bind(publish).bind(NOW as i64).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO retained_publication_redispatch_requests(operation_id,report_id,publication_operation_id,actor_id,request) VALUES($1,$2,NULL,$3,'{}')")
        .bind(Uuid::new_v4()).bind(result).bind(env.f.actor)
        .execute(&pool).await.unwrap();
    held.refused(held.receipt(Uuid::new_v4(), 0), in_flight)
        .await;
    assert_eq!(held.git.operations(), reads, "no Git read while in flight");
}

use aq_delivery::{external_merge as merge, retained_publication as publication};

async fn queue_first(
    held: &Held,
) -> (
    publication::Identity,
    aq_delivery::commands::DeliveryTarget,
    Uuid,
) {
    let env = &held.env;
    let source = admitted(env).await;
    let pool = env.f.db.pool().await;
    let report = env.report.report_id;
    let revision: String =
        sqlx::query_scalar("SELECT report_digest FROM profiled_result_reports WHERE report_id=$1")
            .bind(report)
            .fetch_one(&pool)
            .await
            .unwrap();
    let id = publication::identity(
        &mut pool.acquire().await.unwrap(),
        source.project_id,
        report,
        &revision,
        source.repository_id,
    )
    .await
    .unwrap();
    let git = aq_delivery::commands::GitTarget {
        repository_id: id.repository_id,
        binding_generation: id.binding_generation,
    };
    if aq_delivery::commands::onboarded_target(&pool, id.project_id, git.clone())
        .await
        .unwrap()
        .is_none()
    {
        let onboarding = json!({"binding_generation":id.binding_generation, "request":{"github":{"owner":"aq","name":"fixture"}},"default_branch":"main"});
        sqlx::query("INSERT INTO repository_onboardings(operation_id,actor_id,request_digest,project_id,repository_id,step,state,created_at_ms,updated_at_ms) VALUES($1,$2,repeat('b',64),$3,$4,'bound',$5,$6,$6)")
            .bind(Uuid::new_v4()).bind(env.f.actor).bind(id.project_id).bind(id.repository_id)
            .bind(onboarding).bind(NOW as i64).execute(&pool).await.unwrap();
    }
    let target = aq_delivery::commands::onboarded_target(&pool, id.project_id, git)
        .await
        .unwrap()
        .unwrap();
    let retry = Uuid::new_v4();
    let receipt = publication::authorize_redispatch(&pool, &id, retry, env.f.actor)
        .await
        .unwrap();
    assert_eq!(receipt["state"], "queued");
    (id, target, retry)
}

async fn record_external(
    held: &Held,
    id: &publication::Identity,
    target: &aq_delivery::commands::DeliveryTarget,
) -> Uuid {
    let env = &held.env;
    let merged = merge::Merged {
        pull_request: 22,
        url: "https://github.com/aq/fixture/pull/22".into(),
        pull_request_head: id.head.clone(),
        merge_sha: MAIN.into(),
        base_branch: "main".into(),
        required_checks: vec!["tests".into()],
        fit: merge::Fit::Exact,
        patches: None,
    };
    let verified = Uuid::new_v4();
    let mut tx = env.f.db.pool().await.begin().await.unwrap();
    merge::record(
        &mut tx,
        (target, id),
        (verified, env.f.actor),
        &merged,
        NOW as i64,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    verified
}

async fn enqueue_host_operation(
    held: &Held,
    id: &publication::Identity,
    command: &str,
) -> (Uuid, Value) {
    let pool = held.env.f.db.pool().await;
    let (namespace, operation) = (Uuid::new_v4(), Uuid::new_v4());
    let lineage = &held.env.f.selection.lineage;
    let request = json!({"project": id.project_id, "task":id.task_id, "result_head":id.head,
        "result_ready":{"project_id":id.project_id,"task_id":id.task_id,
            "attempt_id":id.attempt_id,"result_id":id.report_id}});
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest) VALUES($1,1,$2,$3,$4,$5,repeat('a',64),repeat('b',64))")
        .bind(namespace).bind(namespace.to_string()).bind(lineage.workspace_id).bind(lineage.project_id).bind(held.env.f.actor)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,created_at_ms) VALUES($1,$2,1,$3,$4,$5,0,$6,'running',$7)")
        .bind(operation).bind(namespace).bind(operation.to_string()).bind(command).bind(id.task_id.to_string())
        .bind(&request).bind(NOW as i64).execute(&pool).await.unwrap();
    (operation, request)
}

#[tokio::test]
async fn certified_ancestry_settles_an_unissued_first_retry_after_external_merge() {
    use axum::http::StatusCode;

    let held = Box::pin(granted()).await;
    held.history(intact());
    let env = &held.env;
    let pool = env.f.db.pool().await;
    let (id, target, retry) = queue_first(&held).await;
    held.refused(
        held.receipt(Uuid::new_v4(), 0),
        observed::PUBLICATION_IN_FLIGHT,
    )
    .await;
    let verified = record_external(&held, &id, &target).await;

    let (pr, _) = enqueue_host_operation(&held, &id, "pull_request.close").await;
    held.refused(
        held.receipt(Uuid::new_v4(), 0),
        &format!("{}: {pr}", observed::PUBLICATION_IN_FLIGHT),
    )
    .await;
    sqlx::query("UPDATE playbook_host_operations SET status='closed',output='{}',completed_at_ms=$2 WHERE operation_id=$1")
        .bind(pr).bind(NOW as i64).execute(&pool).await.unwrap();

    for (generation, expected_refusal) in [
        (
            id.binding_generation + 1,
            Some("repository binding changed"),
        ),
        (id.binding_generation, None),
    ] {
        sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{repository_binding_generation}',$2) WHERE project_id=$1")
            .bind(id.project_id).bind(json!(generation)).execute(&pool).await.unwrap();
        if let Some(reason) = expected_refusal {
            held.refused(held.receipt(Uuid::new_v4(), 0), reason).await;
        }
    }
    held.history(mode_reverted());
    held.refused(held.receipt(Uuid::new_v4(), 0), observed::REVERTED)
        .await;
    held.history(intact());
    held.refused(held.receipt(Uuid::new_v4(), 1), observed::CI_FAILED)
        .await;

    // Delivery replayed a publication answer from the merge, with no dispatch.
    let (publish, _) = enqueue_host_operation(&held, &id, "branch.publish").await;
    let mut conn = pool.acquire().await.unwrap();
    let recorded = merge::replay(
        &mut conn,
        (id.project_id, id.task_id, id.attempt_id, id.report_id),
        &target,
    )
    .await
    .unwrap()
    .unwrap();
    drop(conn);
    let replay = merge::replay_completion("branch.publish", &recorded).unwrap();
    sqlx::query("UPDATE playbook_host_operations SET status=$2,output=$3,completed_at_ms=$4,
                 request=request || jsonb_build_object('answer_note',$5::text) WHERE operation_id=$1")
        .bind(publish).bind(replay.outcome).bind(replay.output).bind(NOW as i64).bind(replay.diagnostic)
        .execute(&pool).await.unwrap();

    let email = "other-owner@localhost";
    let other = env
        .f
        .state
        .store
        .invite_user(email, aq_server::store::Role::Owner, (env.f.state.clock)())
        .await
        .unwrap();
    let (first, second) = (
        held.receipt(Uuid::new_v4(), 0),
        held.receipt(Uuid::new_v4(), 0),
    );
    let ((first_status, first_answer), (second_status, second_answer)) = tokio::join!(
        held.observe(first.clone()),
        held.observe_as(second.clone(), Some(email))
    );
    let (answer, actor) = match (first_status, second_status) {
        (StatusCode::OK, StatusCode::SERVICE_UNAVAILABLE) => (first_answer, env.f.actor),
        (StatusCode::SERVICE_UNAVAILABLE, StatusCode::OK) => (second_answer, other.id),
        (StatusCode::OK, StatusCode::OK) => {
            assert_eq!(first_answer["delivery"], second_answer["delivery"]);
            let actor =
                serde_json::from_value(first_answer["delivery"]["actor_id"].clone()).unwrap();
            assert!([env.f.actor, other.id].contains(&actor));
            (first_answer, actor)
        }
        _ => panic!("{first_status}: {first_answer}; {second_status}: {second_answer}"),
    };
    assert_eq!(
        answer["delivery"]["superseded_first_publication"],
        json!({"request_id":retry,"verified_merge_id":verified})
    );
    assert_eq!(answer["delivery"]["actor_id"], json!(actor));
    assert_eq!(answer["delivery"]["task_id"], json!(id.task_id));
    assert_eq!(answer["delivery"]["attempt_id"], json!(id.attempt_id));
    assert_eq!(answer["settlement"]["settled"], "completed");
    let reads = held.git.operations();
    for (request, account) in [(first, None), (second, Some(email))] {
        let (status, again) = held.observe_as(request, account).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(answer["delivery"], again["delivery"]);
        assert_eq!(answer["settlement"], again["settlement"]);
    }
    assert_eq!(held.git.operations(), reads);
    assert!(
        reads
            .iter()
            .all(|op| matches!(op.as_str(), "contains" | "capabilities" | "diff.patch"))
    );
    let inspected = publication::inspect(&pool, &id, None).await.unwrap();
    let request = &inspected["redispatches"][0];
    assert_eq!(request["state"], "superseded_by_external_merge");
    assert_eq!(request["merge_operation_id"], json!(verified));
    assert!(request["publication_operation_id"].is_null());
    assert_eq!(held.receipts().await, 1);
    assert!(!env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn external_merge_keeps_the_admitted_first_push_fence_after_an_uncertain_answer() {
    let held = Box::pin(granted()).await;
    held.history(intact());
    let pool = held.env.f.db.pool().await;
    let (id, target, retry) = queue_first(&held).await;
    let (publish, request) = enqueue_host_operation(&held, &id, "branch.publish").await;
    let frozen = aq_delivery::commands::FrozenCommand::new(publish, "branch.publish", &request);
    assert!(publication::reserve(&pool, frozen, &target).await.unwrap());
    record_external(&held, &id, &target).await;
    let reason = format!("{}: {publish}", observed::PUBLICATION_IN_FLIGHT);
    held.refused(held.receipt(Uuid::new_v4(), 0), &reason).await;
    sqlx::query("UPDATE playbook_host_operations SET status='refused',output=$3,completed_at_ms=$2 WHERE operation_id=$1")
        .bind(publish).bind(NOW as i64).bind(json!({"reason":"unreachable"})).execute(&pool).await.unwrap();
    held.refused(held.receipt(Uuid::new_v4(), 0), &reason).await;
    let inspected = publication::inspect(&pool, &id, None).await.unwrap();
    let request = &inspected["redispatches"][0];
    assert_eq!(request["operation_id"], json!(retry));
    assert_eq!(request["state"], "dispatched");
    assert_eq!(request["publication_operation_id"], json!(publish));
    assert!(held.git.operations().is_empty());
}

#[path = "delivered_ancestry/external_settlement.rs"]
mod external_settlement;
#[path = "delivered_ancestry/later_paths.rs"]
mod later_paths;
#[path = "delivered_ancestry/path_proof.rs"]
mod path_proof;
#[path = "delivered_ancestry/squash.rs"]
mod squash;
#[path = "delivered_ancestry/stale_publication.rs"]
mod stale_publication;
