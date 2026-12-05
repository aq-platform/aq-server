//! A deploy commit must be an ancestor of `origin/main` in the repository the
//! server file names.
use crate::protocol::{ErrorCode, valid_commit};
use std::path::Path;
use tokio::process::Command;

/// Whether `commit` is `main_ref` or one of its ancestors. `fetch` first
/// updates `origin`, so a commit merged a moment ago is known.
pub async fn is_on_main(
    repository: &Path,
    main_ref: &str,
    commit: &str,
    fetch: bool,
) -> Result<(), ErrorCode> {
    if !valid_commit(commit) {
        return Err(ErrorCode::InvalidCommit);
    }
    let git = |args: &[&str]| {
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
    };
    if fetch {
        // A failed fetch is not a refusal: the commit may already be known.
        let _ = git(&["fetch", "--quiet", "origin"]).status().await;
    }
    let known = format!("{commit}^{{commit}}");
    let on_main = git(&["merge-base", "--is-ancestor", &known, main_ref])
        .status()
        .await
        .map_err(|_| ErrorCode::NotOnMain)?;
    if on_main.success() {
        Ok(())
    } else {
        Err(ErrorCode::NotOnMain)
    }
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
    async fn only_ancestors_of_main_pass() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "--quiet", "-b", "main"]);
        git(path, &["commit", "--quiet", "--allow-empty", "-m", "one"]);
        let one = git(path, &["rev-parse", "HEAD"]);
        git(path, &["commit", "--quiet", "--allow-empty", "-m", "two"]);
        let two = git(path, &["rev-parse", "HEAD"]);
        git(path, &["checkout", "--quiet", "-b", "side", &one]);
        git(path, &["commit", "--quiet", "--allow-empty", "-m", "side"]);
        let side = git(path, &["rev-parse", "HEAD"]);

        assert_eq!(is_on_main(path, "main", &one, false).await, Ok(()));
        assert_eq!(is_on_main(path, "main", &two, false).await, Ok(()));
        assert_eq!(
            is_on_main(path, "main", &side, false).await,
            Err(ErrorCode::NotOnMain)
        );
        assert_eq!(
            is_on_main(path, "main", &"0".repeat(40), false).await,
            Err(ErrorCode::NotOnMain)
        );
        for bad in ["main", "HEAD~1", "--all", &one[..12]] {
            assert_eq!(
                is_on_main(path, "main", bad, false).await,
                Err(ErrorCode::InvalidCommit),
                "{bad}"
            );
        }
        assert_eq!(
            is_on_main(&path.join("missing"), "main", &one, false).await,
            Err(ErrorCode::NotOnMain)
        );
    }
}
