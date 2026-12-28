//! Restore the exact forge head locally when an AQ refresh moved the PR
//! branch. Central Git's ref sync is limited to the configured source refs.
use super::*;
use crate::{DeliveryError, Result, git_grant::to_aq_git, migration_renumber::ForgeRemote};
use aq_role_settings::delivery::DeliveryLimits;
use bytes::Bytes;
use http_body_util::Full;
use std::{path::Path, process::Stdio};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::{Duration, Instant},
};

impl Delivery {
    /// Fetch the pinned PR branch without a checkout. Import only its exact
    /// fast-forward onto the central ref, using the receive-pack lease.
    pub async fn stage_repair_head(
        &self,
        branch: TaskOperation<'_>,
        socket: &Path,
        (old, head): (&str, &str),
        limits: &DeliveryLimits,
    ) -> Result<()> {
        if !object_id(old) || !object_id(head) {
            return Err(DeliveryError::InvalidInput("repair head"));
        }
        let remote = self
            .forge()
            .git_remote(&branch.target.github)
            .await
            .map_err(|_| DeliveryError::Transport)?;
        let root = self.scratch.clone().ok_or(DeliveryError::Transport)?;
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|_| DeliveryError::Transport)?;
        let dir = root.join(format!("repair-{}-{}", branch.operation, Uuid::new_v4()));
        tokio::fs::create_dir(&dir)
            .await
            .map_err(|_| DeliveryError::Transport)?;
        let reference = task_branch(branch.task);
        let deadline = Instant::now() + Duration::from_millis(limits.git_transfer_timeout_ms);
        let result = tokio::time::timeout_at(deadline, async {
            let mut packet = receive_command(old, head, &reference);
            let room = limits
                .max_push_bytes
                .checked_sub(packet.len() as u64)
                .ok_or(DeliveryError::InvalidInput("repair pack size"))?;
            append_pack(&dir, &remote, &reference, (old, head), room, &mut packet).await?;
            let (request, ()) = http::Request::post("/git-receive-pack")
                .header(
                    http::header::CONTENT_TYPE,
                    "application/x-git-receive-pack-request",
                )
                .body(())
                .map_err(|_| DeliveryError::Protocol)?
                .into_parts();
            let response = to_aq_git(
                (socket, branch.target.git.repository_id, "git-receive-pack"),
                request,
                Full::new(Bytes::from(packet)),
                ((old, &reference, limits.max_push_bytes), None),
                deadline,
            )
            .await
            .map_err(|_| DeliveryError::Transport)?;
            if !response.status().is_success() {
                return Err(DeliveryError::Transport);
            }
            // The caller verifies the ref independently. A lost HTTP
            // response must not give a worker a grant for an unverified head.
            Ok(())
        })
        .await;
        let _ = tokio::fs::remove_dir_all(&dir).await;
        result.map_err(|_| DeliveryError::Transport)?
    }
}

fn receive_command(old: &str, head: &str, reference: &str) -> Vec<u8> {
    let command = format!("{old} {head} {reference}\0report-status\n");
    format!("{:04x}{command}0000", command.len() + 4).into_bytes()
}

async fn append_pack(
    dir: &Path,
    remote: &ForgeRemote,
    reference: &str,
    (old, head): (&str, &str),
    room: u64,
    packet: &mut Vec<u8>,
) -> Result<()> {
    git_output(git(dir).args(["init", "--bare", "--quiet"])).await?;
    let mut fetch = git(dir);
    if let Some(header) = &remote.header {
        fetch
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.extraHeader")
            .env("GIT_CONFIG_VALUE_0", header);
    }
    git_output(fetch.args([
        "fetch",
        "--no-tags",
        "--quiet",
        "--",
        &remote.url,
        &format!("{reference}:refs/heads/repair-source"),
    ]))
    .await?;
    let fetched = git_output(git(dir).args(["rev-parse", "refs/heads/repair-source"])).await?;
    if fetched.trim() != head {
        return Err(DeliveryError::InvalidInput("repair head moved"));
    }
    git_output(git(dir).args(["merge-base", "--is-ancestor", old, head])).await?;
    let mut process = git(dir)
        .args(["pack-objects", "--stdout", "--revs"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| DeliveryError::Transport)?;
    process
        .stdin
        .take()
        .ok_or(DeliveryError::Protocol)?
        .write_all(format!("{head}\n^{old}\n").as_bytes())
        .await
        .map_err(|_| DeliveryError::Transport)?;
    let size = process
        .stdout
        .take()
        .ok_or(DeliveryError::Protocol)?
        .take(room.saturating_add(1))
        .read_to_end(packet)
        .await
        .map_err(|_| DeliveryError::Transport)?;
    if size as u64 > room {
        return Err(DeliveryError::InvalidInput("repair pack size"));
    }
    if !process
        .wait()
        .await
        .map_err(|_| DeliveryError::Transport)?
        .success()
    {
        return Err(DeliveryError::Transport);
    }
    Ok(())
}

fn git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

async fn git_output(command: &mut Command) -> Result<String> {
    let result = command
        .output()
        .await
        .map_err(|_| DeliveryError::Transport)?;
    if !result.status.success() {
        return Err(DeliveryError::Transport);
    }
    String::from_utf8(result.stdout).map_err(|_| DeliveryError::Protocol)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn repair_checkout_pack_advances_only_from_its_exact_lease() {
        let scratch = tempfile::tempdir().unwrap();
        let forge = scratch.path().join("forge");
        let central = scratch.path().join("central");
        let staging = scratch.path().join("staging");
        for dir in [&forge, &central, &staging] {
            tokio::fs::create_dir_all(dir).await.unwrap();
        }
        git_output(git(&forge).args(["init", "--initial-branch=aq/task"]))
            .await
            .unwrap();
        let commit = |message: &'static str| {
            let mut command = git(&forge);
            command.args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "--allow-empty",
                "-m",
                message,
            ]);
            command
        };
        git_output(&mut commit("original")).await.unwrap();
        let head_of = |dir: &Path| {
            let mut command = git(dir);
            command.args(["rev-parse", "refs/heads/aq/task"]);
            command
        };
        let old = git_output(&mut head_of(&forge)).await.unwrap();
        git_output(git(&central).args(["clone", "--bare", forge.to_str().unwrap(), "."]))
            .await
            .unwrap();
        git_output(&mut commit("refreshed")).await.unwrap();
        let head = git_output(&mut head_of(&forge)).await.unwrap();
        let (old, head) = (old.trim(), head.trim());
        let reference = "refs/heads/aq/task";
        let remote = ForgeRemote {
            url: forge.to_str().unwrap().into(),
            header: None,
        };
        let mut packet = receive_command(old, head, reference);
        append_pack(
            &staging,
            &remote,
            reference,
            (old, head),
            1024 * 1024,
            &mut packet,
        )
        .await
        .unwrap();

        let apply = |data: Vec<u8>| {
            let mut receive = git(&central);
            async move {
                let mut child = receive
                    .args(["receive-pack", "--stateless-rpc", "."])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                child.stdin.take().unwrap().write_all(&data).await.unwrap();
                child.wait_with_output().await.unwrap().stdout
            }
        };
        let response = String::from_utf8(apply(packet.clone()).await).unwrap();
        assert!(response.contains("ok refs/heads/aq/task"), "{response}");
        assert_eq!(
            git_output(&mut head_of(&central)).await.unwrap().trim(),
            head
        );
        let replay = String::from_utf8(apply(packet).await).unwrap();
        assert!(replay.contains("ng refs/heads/aq/task"), "{replay}");
        assert_eq!(
            git_output(&mut head_of(&central)).await.unwrap().trim(),
            head
        );
    }
}
