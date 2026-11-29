//! Protected runtime files and session broker configuration.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
pub(crate) fn protected_open(path: &Path, limit: u64) -> Result<std::fs::File> {
    ensure!(
        path.is_absolute() && path.canonicalize()? == path,
        "protected path rejected"
    );
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file()
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o077 == 0
            && m.nlink() == 1
            && m.len() <= limit,
        "protected file rejected"
    );
    Ok(f)
}

pub fn protected_read(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let f = protected_open(path, limit)?;
    let mut b = Vec::new();
    f.take(limit + 1).read_to_end(&mut b)?;
    ensure!(b.len() as u64 <= limit, "protected input bound");
    Ok(b)
}
/// A UI reason before expensive preparation; the final owning transaction
/// repeats the check because another machine may claim capacity meanwhile.
pub(crate) async fn swarm_wait(
    pool: &sqlx::PgPool,
    profile: Option<&serde_json::Value>,
) -> Result<Option<&'static str>> {
    let mut tx = pool.begin().await?;
    if !aq_swarm_settings::admission::available(&mut tx).await? {
        return Ok(None);
    }

    let reason = {
        let provider = profile
            .and_then(|p| p["provider"].as_str())
            .unwrap_or("unknown");
        aq_swarm_settings::admission::supervisor_check(&mut tx, provider).await?
    };
    tx.rollback().await?;
    Ok(reason)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subscription {
    pub server_origin: String,
    pub instructions: String,
    pub control_revision: u64,
    #[serde(default)]
    pub options: std::collections::BTreeMap<String, serde_json::Value>,
}
