//! A bridge test between the isolated sandbox-harness and the real retention
//! and publication services. Harness::new seeds a separate transport offer.
//! This does not attest a live scheduler grant or a production forge.
use super::*;
use aq_delivery::{
    GitHubAdapter, GitHubRepository, Mergeability, PullRequest, PullRequestState,
    commands::{
        Delivery, DeliveryTarget, GitTarget, OpenPullRequest, SocketGit, Step, task_branch,
    },
    github::GitHubResult,
};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn checked(root: &Path) -> Option<String> {
    let p = root.join("private");
    let read = |name: &str| fs::read(p.join(name)).ok();
    let get = |name: &str| serde_json::from_slice::<Value>(&read(name)?).ok();
    let proof = get("validated.json")?;
    let last = get("last-stop")?;
    let run = proof["run"].as_str()?;
    if run.len() != 32 || !run.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let job = get(&format!("job-{run}"))?;
    let sha = proof["snapshot"].as_str()?;
    if p.join("active").try_exists().ok()?
        || p.join("cancel").try_exists().ok()?
        || get("exit.json")?["success"] != true
        || proof["report"]["ok"] != true
        || last["run"] != run
        || last["snapshot"] != sha
        || job[3] != "empty"
        || job[4] != "72"
        || proof["grant"] != hash(&read("play.json")?)
        || read("presented")? != b"accepted"
        || proof["media"][0] != hash(&read("final-0.png")?)
        || proof["media"][0] != hash(&fs::read(root.join("presented.png")).ok()?)
        || sha != snapshot(&root.join("work"))
    {
        return None;
    }
    Some(sha.to_owned())
}

fn snapshot(work: &Path) -> String {
    let mut files = std::collections::BTreeMap::new();
    for name in ["gate.gd", "gate.tscn", "project.godot"] {
        let bytes = fs::read(work.join(name)).unwrap();
        files.insert(name, json!([bytes.len(), hash(&bytes)]));
    }
    hash(&serde_json::to_vec(&files).unwrap())
}

/// File-backed forge limited to the two refs of this disposable bare repo.
struct Forge(PathBuf);
#[async_trait::async_trait]
impl GitHubAdapter for Forge {
    async fn open_or_find(
        &self,
        repo: &GitHubRepository,
        head: &str,
        base: &str,
        title: &str,
        _: &str,
    ) -> GitHubResult<PullRequest> {
        assert_eq!(repo.owner, "fixture");
        assert_eq!(base, "main");
        let head_sha = git_cmd(&self.0, &["rev-parse", &format!("refs/heads/{head}")]).await;
        let base_sha = git_cmd(&self.0, &["rev-parse", "refs/heads/main"]).await;
        assert_ne!(head_sha, base_sha);
        let pr = PullRequest {
            number: 1,
            url: "https://fixture.invalid/pull/1".into(),
            head_sha,
            base_sha,
            base_branch: base.to_owned(),
            state: PullRequestState::Open,
            mergeability: Mergeability::Unknown,
        };
        let file = self.0.join("pr-1.json");
        let record = json!({"head":head,"title":title,"pr":pr});
        if file.exists() {
            assert_eq!(
                serde_json::from_slice::<Value>(&fs::read(file).unwrap()).unwrap(),
                record
            );
        } else {
            fs::write(file, serde_json::to_vec(&record).unwrap()).unwrap();
        }
        Ok(pr)
    }
    async fn pull_request(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        unreachable!()
    }
    async fn checks(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: Option<&[String]>,
    ) -> GitHubResult<aq_delivery::Checks> {
        unreachable!()
    }
    async fn merge(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: aq_delivery::MergeMethod,
        _: &str,
        _: &str,
        _: aq_server::delivery::QueueWait<'_>,
    ) -> GitHubResult<aq_delivery::MergeOutcome> {
        unreachable!()
    }
    async fn close(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        unreachable!()
    }
    async fn delete_branch(
        &self,
        _: &GitHubRepository,
        _: &str,
    ) -> GitHubResult<aq_delivery::BranchDeletion> {
        unreachable!()
    }
}

#[tokio::test]
#[ignore = "requires a completed isolated driver fixture and pinned aq-git and Git"]
async fn validated_gate_to_local_pr() {
    let root = PathBuf::from(std::env::var("AQ_PLAY_TRIAL").unwrap());
    assert!(root.canonicalize().unwrap().starts_with("/tmp"));
    let snapshot_id = checked(&root).expect("missing, stale or cancelled play evidence");
    let mut h = Harness::new().await;
    let bundle = WorkerBundle::play(&mut h, &root).await;
    let (socket, child) = start_real_import(&h).await;
    let repo = h.manifest.source.repository_id;
    let task = Uuid::new_v4();
    let branch = task_branch(task);
    let remote = h.dir.path().join("remote.git");
    git_cmd(
        h.dir.path(),
        &[
            "clone",
            "--bare",
            bundle.seed.to_str().unwrap(),
            "remote.git",
        ],
    )
    .await;
    for r in ["refs/heads/main", &branch] {
        git_cmd(&remote, &["update-ref", r, &bundle.base]).await;
    }
    real_call(&socket,repo,"repo.register",json!({"identity":h.manifest.source.logical_identity,"mode":"central","remote_url":remote,"allow_file_transport":true,"allowed_refs":["refs/heads/main",branch],"allowed_targets":[branch]})).await;
    let svc = service(&h);
    assert!(
        svc.create_candidate(candidate(&h, Uuid::new_v4()))
            .await
            .is_err()
    );
    let ack = bundle.retain(&h).await;
    let receipt = serde_json::from_value(ack["receipt"]["receipt_id"].clone()).unwrap();
    let request = candidate(&h, receipt);
    let result = svc.create_candidate(request.clone()).await.unwrap();
    let head = &result
        .outcome
        .as_ref()
        .unwrap()
        .candidate
        .as_ref()
        .unwrap()
        .hex;
    let publish = PublishRequest {
        context: context(&h),
        candidate_id: request.context.operation_id,
        target: branch.clone(),
        expected_old: h.manifest.source.base.clone(),
    };
    let applied = svc.publish(publish.clone()).await.unwrap();
    assert!(
        matches!(applied.outcome, Ok(PublishResult::Applied { .. })),
        "{applied:?}"
    );
    assert_eq!(svc.publish(publish).await.unwrap().raw, applied.raw);
    let target = DeliveryTarget {
        git: GitTarget {
            repository_id: repo,
            binding_generation: 1,
        },
        github: GitHubRepository {
            owner: "fixture".into(),
            name: "gate".into(),
        },
        default_branch: "main".into(),
    };
    let delivery = Delivery::new(
        Arc::new(SocketGit::new(&socket)),
        Arc::new(Forge(remote.clone())),
    );
    for _ in 0..2 {
        let Step::Done(done) = delivery
            .pull_request_open(
                &target,
                task,
                OpenPullRequest {
                    title: "Fix gate collision",
                    body: "Private Windows validation",
                    known_pr: None,
                    retired: &[],
                    draft: false,
                },
            )
            .await
        else {
            panic!("unexpected retry")
        };
        assert_eq!(done.outcome, "opened");
    }
    let pr: Value = serde_json::from_slice(&fs::read(remote.join("pr-1.json")).unwrap()).unwrap();
    assert_eq!(pr["pr"]["head_sha"], *head);
    assert_eq!(pr["pr"]["base_sha"], h.manifest.source.base.hex);
    git_cmd(
        h.dir.path(),
        &[
            "clone",
            "--no-local",
            "-b",
            branch.strip_prefix("refs/heads/").unwrap(),
            "remote.git",
            "fresh",
        ],
    )
    .await;
    assert_eq!(snapshot(&h.dir.path().join("fresh")), snapshot_id);
    // Optional durable test output for replay after the disposable service
    // goes away. Never export a worker directory, transcript or login.
    if let Some(dest) = std::env::var_os("AQ_PLAY_ARCHIVE") {
        let dest = PathBuf::from(dest);
        fs::create_dir(&dest).unwrap();
        git_cmd(
            &remote,
            &[
                "bundle",
                "create",
                dest.join("gate.bundle").to_str().unwrap(),
                "refs/heads/main",
                &branch,
            ],
        )
        .await;
        fs::write(
            dest.join("pr.json"),
            serde_json::to_vec_pretty(&pr).unwrap(),
        )
        .unwrap();
    }
    println!(
        "play snapshot={snapshot_id} retained={} receipt={receipt} pr={pr}",
        h.manifest.checkpoint.hex
    );
    child.stop().await;
}

#[tokio::test]
#[ignore = "requires an isolated successful driver fixture"]
async fn stale_cancelled_and_missing_evidence_prevent_import() {
    // Never mutate the real receipt or start the Git service on these paths.
    let src = PathBuf::from(std::env::var("AQ_PLAY_TRIAL").unwrap());
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    for folder in ["private", "work"] {
        fs::create_dir(root.join(folder)).unwrap();
    }
    for file in [
        "presented.png",
        "private/exit.json",
        "private/play.json",
        "private/final-0.png",
        "private/validated.json",
        "private/presented",
        "private/last-stop",
        "work/project.godot",
        "work/gate.gd",
        "work/gate.tscn",
    ] {
        fs::copy(src.join(file), root.join(file)).unwrap();
    }
    let stop = root.join("private/last-stop");
    let mut value: Value = serde_json::from_slice(&fs::read(&stop).unwrap()).unwrap();
    assert!(checked(root).is_none());
    let run = value["run"].as_str().unwrap();
    assert!(run.len() == 32 && run.bytes().all(|b| b.is_ascii_hexdigit()));
    let job = format!("private/job-{run}");
    fs::copy(src.join(&job), root.join(&job)).unwrap();
    assert!(checked(root).is_some());
    let cancel = root.join("private/cancel");
    fs::write(&cancel, "stop").unwrap();
    assert!(checked(root).is_none());
    fs::remove_file(cancel).unwrap();
    value["run"] = json!("stale");
    fs::write(stop, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(checked(root).is_none());
}
