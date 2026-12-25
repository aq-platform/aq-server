//! A deploy commit must be an ancestor of `origin/main` in the repository the
//! server file names.
use crate::protocol::{ErrorCode, valid_commit};
use std::path::Path;
use tokio::process::Command;

fn git(repository: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(repository)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    command
}

/// Refreshes the `origin` branch `main_ref` names and answers its tracking ref.
async fn fetch(repository: &Path, main_ref: &str) -> Result<String, ErrorCode> {
    let branch = main_ref
        .strip_prefix("refs/remotes/origin/")
        .or_else(|| main_ref.strip_prefix("origin/"))
        .or_else(|| main_ref.strip_prefix("refs/heads/"))
        .unwrap_or(main_ref);
    let tracking_ref = format!("refs/remotes/origin/{branch}");
    let refspec = format!("+refs/heads/{branch}:{tracking_ref}");
    // Specify both refs so a narrow or mirror clone's fetch mapping cannot
    // leave the ancestry check pointed at a stale ref.
    let fetched = git(
        repository,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--refmap=",
            "origin",
            &refspec,
        ],
    )
    .status()
    .await
    .map_err(|_| ErrorCode::FetchFailed)?;
    if !fetched.success() {
        return Err(ErrorCode::FetchFailed);
    }
    Ok(tracking_ref)
}

/// Whether `commit` is at or behind the freshly fetched `origin` branch.
pub async fn is_on_main(repository: &Path, main_ref: &str, commit: &str) -> Result<(), ErrorCode> {
    if !valid_commit(commit) {
        return Err(ErrorCode::InvalidCommit);
    }
    let tracking_ref = fetch(repository, main_ref).await?;
    let known = format!("{commit}^{{commit}}");
    let on_main = git(
        repository,
        &["merge-base", "--is-ancestor", &known, &tracking_ref],
    )
    .status()
    .await
    .map_err(|_| ErrorCode::NotOnMain)?;
    if on_main.success() {
        Ok(())
    } else {
        Err(ErrorCode::NotOnMain)
    }
}

/// Whether the deployed commit `live` is `commit` or descends from it: the change runs. The
/// branch is fetched only when the repository lacks `live`. False when it cannot be told.
pub async fn runs(repository: &Path, main_ref: &str, live: &str, commit: &str) -> bool {
    if !valid_commit(live) || !valid_commit(commit) {
        return false;
    }
    if live == commit {
        return true;
    }
    let (live, commit) = (format!("{live}^{{commit}}"), format!("{commit}^{{commit}}"));
    let succeeds = |args: &[&str]| {
        let mut command = git(repository, args);
        async move { command.status().await.is_ok_and(|s| s.success()) }
    };
    if !succeeds(&["cat-file", "-e", &live]).await && fetch(repository, main_ref).await.is_err() {
        return false;
    }
    succeeds(&["merge-base", "--is-ancestor", &commit, &live]).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as Sync;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Sync::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    #[tokio::test]
    async fn refreshes_stale_origin_main_before_checking_ancestors() {
        let forge = tempfile::tempdir().unwrap();
        let upstream = forge.path();
        git(upstream, &["init", "--quiet", "-b", "main"]);
        git(
            upstream,
            &["commit", "--quiet", "--allow-empty", "-m", "one"],
        );
        let one = git(upstream, &["rev-parse", "HEAD"]);
        git(upstream, &["checkout", "--quiet", "-b", "side"]);
        git(
            upstream,
            &["commit", "--quiet", "--allow-empty", "-m", "side"],
        );
        let side = git(upstream, &["rev-parse", "HEAD"]);
        git(upstream, &["checkout", "--quiet", "main"]);

        let checkout = tempfile::tempdir().unwrap();
        let path = checkout.path();
        git(path, &["clone", "--quiet", upstream.to_str().unwrap(), "."]);
        git(
            path,
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/side:refs/remotes/origin/side",
            ],
        );
        git(
            upstream,
            &["commit", "--quiet", "--allow-empty", "-m", "two"],
        );
        let two = git(upstream, &["rev-parse", "HEAD"]);

        let main_ref = "refs/remotes/origin/main";
        assert_eq!(git(path, &["rev-parse", main_ref]), one);
        assert_eq!(is_on_main(path, main_ref, &two).await, Ok(()));
        assert_eq!(git(path, &["rev-parse", main_ref]), two);
        assert_eq!(is_on_main(path, "origin/main", &one).await, Ok(()));
        assert_eq!(
            is_on_main(path, "main", &side).await,
            Err(ErrorCode::NotOnMain)
        );
        assert_eq!(
            is_on_main(path, main_ref, &"0".repeat(40)).await,
            Err(ErrorCode::NotOnMain)
        );
    }

    #[tokio::test]
    async fn fetch_failure_refuses_even_a_cached_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "--quiet", "-b", "main"]);
        git(path, &["commit", "--quiet", "--allow-empty", "-m", "one"]);
        let one = git(path, &["rev-parse", "HEAD"]);
        git(path, &["update-ref", "refs/remotes/origin/main", &one]);

        for bad in ["main", "HEAD~1", "--all", &one[..12]] {
            assert_eq!(
                is_on_main(path, "origin/main", bad).await,
                Err(ErrorCode::InvalidCommit),
                "{bad}"
            );
        }
        assert_eq!(
            is_on_main(path, "origin/main", &one).await,
            Err(ErrorCode::FetchFailed)
        );
    }

    #[tokio::test]
    async fn a_commit_runs_once_the_deployed_commit_descends_from_it() {
        let forge = tempfile::tempdir().unwrap();
        let upstream = forge.path();
        git(upstream, &["init", "--quiet", "-b", "main"]);
        let commit = |message: &str| {
            git(
                upstream,
                &["commit", "--quiet", "--allow-empty", "-m", message],
            );
            git(upstream, &["rev-parse", "HEAD"])
        };
        let (old, fix) = (commit("old"), commit("fix"));
        let checkout = tempfile::tempdir().unwrap();
        let path = checkout.path();
        git(path, &["clone", "--quiet", upstream.to_str().unwrap(), "."]);
        let later = commit("later");

        assert!(runs(path, "main", &fix, &fix).await);
        assert!(runs(path, "main", &fix, &old).await);
        assert!(
            !runs(path, "main", &old, &fix).await,
            "deployed before the fix"
        );
        // The checkout has not seen the deployed commit yet: it is fetched.
        assert!(runs(path, "main", &later, &fix).await);
        assert!(!runs(path, "main", &later, &"0".repeat(40)).await);
        assert!(!runs(path, "main", "main", &fix).await);
    }
}
