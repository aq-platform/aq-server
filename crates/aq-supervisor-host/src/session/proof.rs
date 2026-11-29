//! A tmux proof alone cannot account for native descendants that escaped the pane.
use super::Controller;
use anyhow::Context;
use anyhow::{Result, ensure};

fn native_processes() -> Result<Vec<i32>> {
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        // /proc/PID ownership changes to root for non-dumpable processes.
        // The native launcher deliberately sets PR_SET_DUMPABLE=0, so inspect
        // the kernel's UID fields, never the directory's metadata owner.
        match std::fs::read_to_string(entry.path().join("status")) {
            Ok(status) => {
                let uids = status
                    .lines()
                    .find_map(|line| line.strip_prefix("Uid:"))
                    .context("process UID unavailable")?;
                let uids = uids
                    .split_whitespace()
                    .map(str::parse::<u32>)
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                ensure!(uids.len() == 4, "process UID fields unavailable");
                if uids.contains(&crate::subscription::Identity::NATIVE.run_as) {
                    pids.push(pid);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(pids)
}
impl Controller {
    pub(super) fn kill_native(&self) -> Result<()> {
        if !self.identity.drop_privileges {
            return Ok(());
        }
        for pid in native_processes()? {
            // This container has a private PID namespace and one native identity.
            if unsafe { libc::kill(pid, libc::SIGKILL) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error.into());
                }
            }
            // The controller is PID 1 in production. Escaped grandchildren
            // reparented to it must be reaped as well as killed; a zombie
            // still occupies /proc and cannot satisfy the stop proof.
            let mut status = 0;
            let reaped = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            if reaped < 0 {
                let error = std::io::Error::last_os_error();
                if !matches!(error.raw_os_error(), Some(libc::ECHILD | libc::EINTR)) {
                    return Err(error.into());
                }
            }
        }
        Ok(())
    }
    pub async fn stop_proven(&self) -> Result<bool> {
        ensure!(!self.exists().await?, "tmux session still exists");
        Ok(!self.identity.drop_privileges || native_processes()?.is_empty())
    }
}
