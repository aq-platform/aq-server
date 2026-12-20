//! Optional private repository creation. This is a separate request type in
//! the existing spool. The host fixes the organization, executable, endpoint,
//! visibility and output. No credential or shell command crosses the spool.
use crate::spool::{Spool, read_bounded};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    path::Path,
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};
use uuid::Uuid;

const MAX_AGE: u64 = 60;

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone)]
#[serde(deny_unknown_fields)]
struct Create {
    operation_id: Uuid,
    owner: String,
    name: String,
    expires: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    request: Create,
    repository_id: Option<u64>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn valid(owner: &str, name: &str) -> bool {
    (1..=39).contains(&owner.len())
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && (1..=100).contains(&name.len())
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn write(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    let temp = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    fs::rename(temp, path)
}

fn receipt(path: &Path, req: &Create) -> io::Result<Option<Receipt>> {
    let bytes = match read_bounded(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let result: Receipt = serde_json::from_slice(&bytes)?;
    if result.request.operation_id != req.operation_id
        || result.request.owner != req.owner
        || result.request.name != req.name
    {
        return Err(io::Error::other("repository receipt mismatch"));
    }
    if result.repository_id == Some(0) {
        return Err(io::Error::other("invalid GitHub repository id"));
    }
    Ok(Some(result))
}

/// Called only for an authenticated owner's persisted project.create operation.
/// A successful replay returns the original GitHub id, even after a restart.
/// None means a terminal refusal, while I/O errors can be retried.
pub async fn create_private(
    spool_dir: &Path,
    operation_id: Uuid,
    owner: &str,
    name: &str,
) -> io::Result<Option<u64>> {
    if operation_id.is_nil() || !valid(owner, name) {
        return Err(io::Error::other("invalid repository name"));
    }
    let req = Create {
        operation_id,
        owner: owner.into(),
        name: name.into(),
        expires: now() + MAX_AGE,
    };
    let fname = format!("{operation_id}.private-repo");
    let result = spool_dir.join("receipts").join(&fname);
    if let Some(saved) = receipt(&result, &req)? {
        return Ok(saved.repository_id);
    }
    let path = spool_dir.join("requests").join(&fname);
    write(&path, &req)?;
    timeout(Duration::from_secs(25), async {
        loop {
            sleep(Duration::from_millis(200)).await;
            if let Some(saved) = receipt(&result, &req)? {
                return Ok(saved.repository_id);
            }
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "waiting for host"))?
}

/// A single non-interactive API call. The numeric ID pins seeding to the
/// exact new repository and prevents adopting an unrelated existing one.
async fn create(owner: &str, name: &str) -> Option<u64> {
    let mut command = Command::new("/usr/bin/gh");
    command
        .args([
            "api",
            "--hostname",
            "github.com",
            "--method",
            "POST",
            &format!("orgs/{owner}/repos"),
            "-f",
            &format!("name={name}"),
            "-F",
            "private=true",
            "--jq",
            ".id",
        ])
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let out = timeout(Duration::from_secs(15), command.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    std::str::from_utf8(&out.stdout)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
}

/// The existing host spool service executes only when its owner explicitly
/// configured one organization. Never try a second creation after a receipt.
pub async fn create_waiting(spool: &Spool, owner: &str) -> io::Result<()> {
    let dir = spool.dir.join("requests");
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("private-repo")
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        let Ok(bytes) = read_bounded(&path) else {
            continue;
        };
        let Ok(request) = serde_json::from_slice::<Create>(&bytes) else {
            continue;
        };
        if entry.file_name()
            != std::ffi::OsStr::new(&format!("{}.private-repo", request.operation_id))
        {
            continue;
        }
        let result = spool.dir.join("receipts").join(entry.file_name());
        if !result.try_exists()? {
            let at = now();
            if at >= request.expires {
                fs::remove_file(path)?;
                continue;
            }
            let repository_id = if request.expires <= at + MAX_AGE
                && !request.operation_id.is_nil()
                && request.owner.eq_ignore_ascii_case(owner)
                && valid(owner, &request.name)
            {
                create(owner, &request.name).await
            } else {
                None
            };
            fs::create_dir_all(spool.dir.join("receipts"))?;
            write(
                &result,
                &Receipt {
                    request,
                    repository_id,
                },
            )?;
        }
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn refuses_other_owners_and_replays_only_the_exact_repository() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        fs::create_dir(dir.path().join("requests")).unwrap();
        let id = Uuid::new_v4();
        let request = Create {
            operation_id: id,
            owner: "other".into(),
            name: "demo".into(),
            expires: now() + 30,
        };
        let key = format!("{id}.private-repo");
        write(&dir.path().join("requests").join(&key), &request).unwrap();
        assert!(spool.pending().unwrap().is_empty());
        create_waiting(&spool, "acme").await.unwrap();
        assert_eq!(
            create_private(dir.path(), id, "other", "demo")
                .await
                .unwrap(),
            None
        );
        write(
            &dir.path().join("receipts").join(key),
            &Receipt {
                request,
                repository_id: Some(123),
            },
        )
        .unwrap();
        assert_eq!(
            create_private(dir.path(), id, "other", "demo")
                .await
                .unwrap(),
            Some(123)
        );
        assert!(
            create_private(dir.path(), id, "other", "else")
                .await
                .is_err()
        );
        for bad in [
            "",
            "..",
            "bad/name",
            "x --public",
            "$(touch x)",
            "org:abc",
            "x\ny",
        ] {
            assert!(!valid("acme", bad));
        }
    }
}
