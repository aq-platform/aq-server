use super::*;
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}
fn plan(base: String, head: String, patch: &[u8]) -> Plan {
    Plan {
        operation: Uuid::new_v4(),
        predecessor: Uuid::new_v4(),
        report: Uuid::new_v4(),
        revision: "a".repeat(64),
        project: Uuid::new_v4(),
        repository: Uuid::new_v4(),
        generation: 1,
        task: TaskRevision {
            workspace_id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            version: 1,
            content_revision: 1,
        },
        source_operation: Uuid::new_v4(),
        source_base: base,
        source_head: head,
        original_content: json!({"title":"implement","body":"preserve existing work","acceptance_criteria":"source is new"}),
        original_criteria: json!([{"id":"one","text":"source is new"}]),
        original_checks: vec![],
        original_conclusion: "Changes: implementation retained".into(),
        patch_sha256: Digest::of(patch).as_str().into(),
        patch_base64: STANDARD.encode(patch),
    }
}
fn apply(dir: &Path, bytes: &[u8]) -> bool {
    let mut child = Command::new("git")
        .current_dir(dir)
        .args(["apply", "--3way", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    child.wait().unwrap().success()
}
fn commit(dir: &Path, message: &str) -> String {
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}
#[test]
fn retained_patch_integrates_over_external_main_and_keeps_unrelated_edit() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    git(
        root,
        &["init", "--bare", "--initial-branch=main", "remote.git"],
    );
    git(root, &["clone", "remote.git", "worker"]);
    let worker = root.join("worker");
    std::fs::write(worker.join("source"), "old\n").unwrap();
    commit(&worker, "initial published main");
    git(&worker, &["push", "origin", "HEAD:main"]);
    // An external advance followed by refresh: the admitted named base is exact.
    std::fs::write(worker.join("external"), "first external advance\n").unwrap();
    let admitted = commit(&worker, "external main");
    git(&worker, &["push", "origin", "HEAD:main"]);
    git(root, &["clone", "remote.git", "external"]);
    std::fs::write(worker.join("source"), "new\n").unwrap();
    let retained = commit(&worker, "retained implementation");
    let patch = git(
        &worker,
        &["diff", "--binary", "--full-index", &admitted, &retained],
    );
    let original = plan(
        admitted.clone(),
        retained.clone(),
        format!("{patch}\n").as_bytes(),
    );
    let frozen = serde_json::to_vec(&original).unwrap();
    let external = root.join("external");
    std::fs::write(external.join("unrelated"), "concurrent unrelated work\n").unwrap();
    let main = commit(&external, "advance during delivery");
    git(&external, &["push", "origin", "HEAD:main"]);
    let refused = Command::new("git")
        .current_dir(&worker)
        .args(["push", "origin", "HEAD:main"])
        .output()
        .unwrap();
    assert!(
        !refused.status.success(),
        "retained result cannot fast-forward"
    );
    git(root, &["clone", "remote.git", "integration"]);
    let integration = root.join("integration");
    assert_eq!(git(&integration, &["rev-parse", "HEAD"]), main);
    assert!(original.validate());
    let supplied = STANDARD.decode(&original.patch_base64).unwrap();
    assert!(apply(&integration, &supplied));
    let integrated = commit(&integration, "integrate retained patch");
    // Actual focused CI over the integrated tree, bound to its exact commit.
    let ci = Command::new("sh").current_dir(&integration)
        .args(["-c", "test \"$(cat source)\" = new && test \"$(cat unrelated)\" = 'concurrent unrelated work'"])
        .status().unwrap();
    assert!(ci.success());
    assert!(passed(&[CiCommand {
        command: "verify source and unrelated file".into(),
        exit_code: ci.code().unwrap()
    }]));
    // Compare-and-set lease plus Git's normal fast-forward check; never force.
    assert_eq!(
        git(&integration, &["ls-remote", "origin", "refs/heads/main"])
            .split_whitespace()
            .next(),
        Some(main.as_str())
    );
    git(&integration, &["push", "origin", "HEAD:main"]);
    assert_eq!(
        git(&integration, &["ls-remote", "origin", "refs/heads/main"])
            .split_whitespace()
            .next(),
        Some(integrated.as_str())
    );
    assert_eq!(git(&worker, &["rev-parse", "HEAD"]), retained);
    assert_eq!(serde_json::to_vec(&original).unwrap(), frozen);
    // The same retained patch conflicts substantively with a competing edit.
    git(root, &["clone", "remote.git", "conflict"]);
    let conflict = root.join("conflict");
    git(&conflict, &["checkout", "--detach", &admitted]);
    std::fs::write(conflict.join("source"), "competing implementation\n").unwrap();
    commit(&conflict, "substantive conflict");
    assert!(!apply(&conflict, &supplied));
    assert_eq!(
        git(&conflict, &["diff", "--name-only", "--diff-filter=U"]),
        "source"
    );
}

#[test]
fn recovery_input_is_complete_bounded_and_check_receipts_cannot_turn_red_green() {
    let mut p = plan("a".repeat(40), "b".repeat(40), b"patch bytes\n");
    let text = p.startup(32768, 512).unwrap();
    assert!(text.contains(&p.patch_base64));
    assert!(text.contains("original_criteria"));
    assert!(text.contains("no human phase approval"));
    assert!(text.contains("result.integration.submit"));
    assert!(text.contains("/v1/agent/results/integration/check"));
    assert!(p.startup(512, 512).is_none());
    let retained = p.startup_from(32768, 512, true).unwrap();
    assert!(retained.contains("resumes from the retained task branch head"));
    assert!(!retained.contains("Use git apply --3way"));
    assert!(p.startup_from(512, 512, true).is_none());
    assert!(!passed(&[]));
    assert!(!passed(&[CiCommand {
        command: "CI red".into(),
        exit_code: 1
    }]));
    assert_eq!(p.checks(), vec![required_check()]);
    p.patch_sha256 = "c".repeat(64);
    assert!(!p.validate());
    assert!(p.startup(32768, 0).is_none());
}
