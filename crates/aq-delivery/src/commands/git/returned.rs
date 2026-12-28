//! A classified return prepared centrally with the operations the pinned
//! aq-git service registers (0.2.0, protocol v1). There is no custom
//! `source.prepare_return` command. The exact steps are:
//!
//! 1. `candidate.create` with no sources retains the exact leased task head.
//! 2. `candidate.create` (`git-ort-v1`) merges that retained head into the
//!    exact default-branch head. Main is the base, so main's committed
//!    submodule declarations and pins are the protected state, and every LFS
//!    object of the merged tree must already be in central custody.
//! 3. `artifact.export` of the merge over main, staged under the artifact
//!    staging contract, and `artifact.import` scoped to the task ref with main
//!    as its base. Its receipt is the accepted source the pre-receive hook
//!    requires before an LFS-bearing tree may reach a task branch; main's own
//!    history, pins and pointers are the baseline, not new task work.
//! 4. A receive-pack of an empty pack moves only the granted task ref, from the
//!    exact lease to the merge. The merge is already in central custody, and
//!    Git's own old-value check is the compare and swap.
//!
//! Every operation ID derives from the repository, binding generation, task ref,
//! lease and main head, so a retry or restart replays the journaled results. A
//! git-ort conflict moves no ref and keeps the conflicted candidate as evidence.
use super::*;
use std::path::Path;

/// The empty pack (`PACK`, version 2, no objects) and its SHA-1 trailer.
const EMPTY_PACK: [u8; 32] = [
    0x50, 0x41, 0x43, 0x4b, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x02, 0x9d, 0x08, 0x82,
    0x3b, 0xd8, 0xa8, 0xea, 0xb5, 0x10, 0xad, 0x6a, 0xc7, 0x5c, 0x82, 0x3c, 0xfd, 0x3e, 0xd3, 0x1e,
];
const RETAIN_MESSAGE: &str = "Retain returned task";

/// The exact inputs of one returned checkout.
pub struct ReturnRequest<'a> {
    /// The granted task ref, as recorded in the grant (never reconstructed).
    pub task_ref: &'a str,
    /// The task ref's head that the offer leased.
    pub lease: &'a str,
    /// The default branch's exact head to integrate.
    pub main: &'a str,
    /// aq-git's state root, for the artifact staging contract.
    pub git_root: &'a Path,
    /// aq-git's Git smart-HTTP socket.
    pub http_socket: &'a Path,
    /// Settings `delivery-limits.max_push_bytes`.
    pub max_push_bytes: u64,
}

/// What preparing a returned checkout came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReturnCheckout {
    /// The granted task ref is at `checkout`, the merge of main into the lease.
    Prepared { checkout: String },
    /// git-ort could not merge main cleanly. No ref moved. aq-git retains the
    /// conflicted candidate, which names the paths (at most 16 here).
    Conflicted {
        candidate: Uuid,
        paths: Vec<String>,
        count: u64,
    },
}

/// The operation identities of one returned checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReturnOperations {
    pub retain: Uuid,
    pub merge: Uuid,
    pub export: Uuid,
    pub incoming: Uuid,
    pub import: Uuid,
    /// The `AQ-Attempt` scope of the import receipt and the push.
    pub scope: Uuid,
}
impl ReturnOperations {
    pub fn new(repo: &GitTarget, task_ref: &str, lease: &str, main: &str) -> Self {
        let key = Uuid::new_v5(
            &repo.repository_id,
            json!([
                "returned_checkout_v1",
                repo.binding_generation,
                task_ref,
                lease,
                main
            ])
            .to_string()
            .as_bytes(),
        );
        let id = |step: &str| Uuid::new_v5(&key, step.as_bytes());
        Self {
            retain: id("retain"),
            merge: id("merge"),
            export: id("export"),
            incoming: id("incoming"),
            import: id("import"),
            scope: id("scope"),
        }
    }
}

fn failure(code: &str, message: impl Into<String>) -> GitFailure {
    GitFailure {
        code: code.into(),
        message: message.into(),
        transient: false,
        details: Value::Null,
    }
}
fn moved() -> GitFailure {
    failure(
        "task_ref_moved",
        "the granted task ref is no longer at the leased commit",
    )
}
fn staging() -> GitFailure {
    GitFailure {
        code: "artifact_staging".into(),
        message: "the export could not be staged for import".into(),
        transient: true,
        details: Value::Null,
    }
}

impl SocketGit {
    /// Merge the exact default-branch head into the exact leased task head and
    /// move only the granted task ref there, under the lease. A conflict, a
    /// moved ref or an unsupported peer leaves the task ref where it was.
    pub async fn prepare_return_checkout(
        &self,
        repo: &GitTarget,
        r: ReturnRequest<'_>,
    ) -> Result<ReturnCheckout, GitFailure> {
        let task_ref = task_ref(r.task_ref)?;
        let (lease, main) = (sha1(r.lease)?, sha1(r.main)?);
        let ids = ReturnOperations::new(repo, task_ref, r.lease, r.main);
        if self.show_ref(repo, task_ref).await?.as_deref() != Some(r.lease) {
            return Err(moved());
        }
        self.retain_exact(repo, ids.retain, r.lease, None, RETAIN_MESSAGE)
            .await?;
        let sources = json!([{"oid":lease,"retention_handle":ids.retain}]);
        let message = format!(
            "Merge main into {}",
            task_ref.trim_start_matches("refs/heads/")
        );
        let merged = self
            .call(
                (ids.merge, "candidate.create"),
                repo,
                json!({"base":main,"sources":sources,"merge_profile":"git-ort-v1",
                    "commit":{"name":"AQ","email":"aq@example.invalid","message":message}}),
            )
            .await?;
        if merged["candidate_id"] != json!(ids.merge)
            || merged["retention_handle"] != json!(ids.merge)
            || merged["base"] != main
            || merged["sources"] != sources
        {
            return Err(GitFailure::protocol());
        }
        let checkout = match merged["state"].as_str() {
            Some("ready") if merged["candidate"] == merged["clean_prefix"] => {
                sha1_hex(&merged["candidate"])?
            }
            Some("conflicted") if merged["candidate"].is_null() => {
                return conflicted(ids.merge, &merged);
            }
            _ => return Err(GitFailure::protocol()),
        };
        if checkout == r.lease || checkout == r.main {
            return Err(GitFailure::protocol());
        }
        let checkout_oid = sha1(&checkout)?;
        // The accepted range is the merge over main: the task's own commits
        // and the merge commit. Main's history (its pins and LFS pointers) is
        // the protected baseline, not new task work.
        let exported = self
            .call(
                (ids.export, "artifact.export"),
                repo,
                json!({"source":checkout_oid,"base":main,"retention_handle":ids.merge}),
            )
            .await?;
        let manifest = &exported["manifest"];
        if exported["artifact_handle"] != json!(ids.export)
            || manifest["source"] != checkout_oid
            || manifest["base"] != main
        {
            return Err(GitFailure::protocol());
        }
        let incoming = stage(r.git_root, ids.export, ids.incoming).await?;
        let receipt = self
            .call(
                (ids.import, "artifact.import"),
                repo,
                json!({"artifact_handle":ids.incoming,"attempt_id":ids.scope,"base":main,
                    "source":checkout_oid,"task_ref":task_ref}),
            )
            .await;
        // The receipt records everything a replay needs; the staged copy is spent.
        let _ = tokio::fs::remove_dir_all(&incoming).await;
        let receipt = receipt?;
        if receipt["operation_id"] != json!(ids.import)
            || receipt["attempt_id"] != json!(ids.scope)
            || receipt["base"] != main
            || receipt["source"] != checkout_oid
            || receipt["binding_generation"] != repo.binding_generation
        {
            return Err(GitFailure::protocol());
        }
        let report = crate::git_grant::push_accepted(
            r.http_socket,
            repo,
            (task_ref, r.lease, &checkout),
            (r.main, ids.import, ids.scope),
            r.max_push_bytes,
        )
        .await;
        // A lost reply is settled by the ref itself; Git's old-value check
        // already refused any update from another head.
        match self.show_ref(repo, task_ref).await?.as_deref() {
            Some(head) if head == checkout => {}
            Some(head) if head == r.lease => {
                return Err(failure(
                    "push_refused",
                    report.unwrap_or_else(|_| "the Git HTTP service did not answer".into()),
                ));
            }
            _ => return Err(moved()),
        }
        for handle in [ids.export, ids.merge, ids.retain] {
            // Best effort: the task ref now keeps every object reachable.
            let _ = self.release_handle(repo, handle).await;
        }
        Ok(ReturnCheckout::Prepared { checkout })
    }

    /// `retention.inspect` then `retention.release` of exactly the inspected refs.
    async fn release_handle(&self, repo: &GitTarget, handle: Uuid) -> Result<(), GitFailure> {
        let record = self
            .call(
                (Uuid::new_v4(), "retention.inspect"),
                repo,
                json!({"handle_id":handle}),
            )
            .await?;
        if record["id"] != json!(handle) || record["state"] != "active" {
            return Ok(());
        }
        self.call(
            (
                Uuid::new_v5(&handle, b"returned-checkout-release"),
                "retention.release",
            ),
            repo,
            json!({"handle_id":handle,"expected_generation":record["generation"],
                "refs":record["refs"],"reason":"returned checkout is on its task ref"}),
        )
        .await
        .map(|_| ())
    }
}

fn conflicted(candidate: Uuid, merged: &Value) -> Result<ReturnCheckout, GitFailure> {
    let count = merged["conflict_path_count"]
        .as_u64()
        .ok_or_else(GitFailure::protocol)?;
    let paths = merged["conflicting_paths"]
        .as_array()
        .ok_or_else(GitFailure::protocol)?
        .iter()
        .take(16)
        .map(|path| {
            let raw = path["value"]
                .as_str()
                .filter(|_| path["encoding"] == "hex")
                .and_then(|value| hex::decode(value).ok())
                .ok_or_else(GitFailure::protocol)?;
            Ok(String::from_utf8_lossy(&raw).into_owned())
        })
        .collect::<Result<Vec<_>, GitFailure>>()?;
    Ok(ReturnCheckout::Conflicted {
        candidate,
        paths,
        count,
    })
}

/// Copy the export into `artifacts/incoming/<incoming>` of the aq-git root,
/// atomically. An earlier attempt may already have staged it.
async fn stage(root: &Path, export: Uuid, incoming: Uuid) -> Result<PathBuf, GitFailure> {
    let from = root.join("artifacts").join(export.to_string());
    let parent = root.join("artifacts/incoming");
    let to = parent.join(incoming.to_string());
    if tokio::fs::try_exists(&to).await.map_err(|_| staging())? {
        return Ok(to);
    }
    let partial = parent.join(format!("{incoming}.partial"));
    let _ = tokio::fs::remove_dir_all(&partial).await;
    tokio::fs::create_dir_all(&partial)
        .await
        .map_err(|_| staging())?;
    for name in ["manifest.json", "objects.bundle"] {
        tokio::fs::copy(from.join(name), partial.join(name))
            .await
            .map_err(|_| staging())?;
    }
    tokio::fs::rename(&partial, &to)
        .await
        .map_err(|_| staging())?;
    Ok(to)
}

/// The body of a receive-pack that moves `task_ref` from `old` to `new`
/// without sending objects.
pub(crate) fn empty_push(task_ref: &str, old: &str, new: &str) -> Vec<u8> {
    let command = format!("{old} {new} {task_ref}\0report-status\n");
    let mut body = format!("{:04x}{command}0000", command.len() + 4).into_bytes();
    body.extend_from_slice(&EMPTY_PACK);
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_empty_pack_has_its_sha1_trailer_and_one_command() {
        // The trailer is SHA-1 of the 12-byte header; recompute it with Git.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.pack");
        std::fs::write(&path, EMPTY_PACK).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .stdin(std::fs::File::open(&path).unwrap())
                .output()
                .unwrap()
        };
        assert!(git(&["init", "--bare", "-q", "."]).status.success());
        let verified = git(&["index-pack", "--stdin"]);
        assert!(
            verified.status.success(),
            "{}",
            String::from_utf8_lossy(&verified.stderr)
        );
        let (old, new) = ("a".repeat(40), "b".repeat(40));
        let body = empty_push("refs/heads/aq/x", &old, &new);
        let command = format!("{old} {new} refs/heads/aq/x\0report-status\n");
        assert_eq!(&body[..4], format!("{:04x}", command.len() + 4).as_bytes());
        assert!(body.ends_with(&EMPTY_PACK));
        assert_eq!(&body[body.len() - 36..body.len() - 32], b"0000");
        // Identities are stable per input and distinct per step.
        let repo = GitTarget {
            repository_id: Uuid::from_u128(7),
            binding_generation: 3,
        };
        let ids = ReturnOperations::new(&repo, "refs/heads/aq/x", &old, &new);
        assert_eq!(
            ids,
            ReturnOperations::new(&repo, "refs/heads/aq/x", &old, &new)
        );
        assert_ne!(
            ids,
            ReturnOperations::new(&repo, "refs/heads/aq/y", &old, &new)
        );
        let all = [
            ids.retain,
            ids.merge,
            ids.export,
            ids.incoming,
            ids.import,
            ids.scope,
        ];
        let unique: std::collections::BTreeSet<_> = all.iter().collect();
        assert_eq!(unique.len(), all.len());
    }
}
