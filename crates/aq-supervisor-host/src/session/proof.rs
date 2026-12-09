//! A tmux proof alone cannot account for native descendants that escaped the pane.
use super::Controller;
use anyhow::Context;
use anyhow::{Result, ensure};
use std::path::Path;

/// One process as the kernel reports it in `/proc/PID/stat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Process {
    pub pid: i32,
    pub parent: i32,
    pub state: char,
}
impl Process {
    fn zombie(&self) -> bool {
        self.state == 'Z'
    }
}

// A PID can exit between opening a procfs file and reading from it.
fn process_gone(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

/// The process, or none once it is gone (reaped or never existed).
pub(super) fn process(pid: i32) -> Result<Option<Process>> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(e) if process_gone(&e) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    // The command name may itself contain ") ", so split after the last one.
    let (_, rest) = stat.rsplit_once(") ").context("process stat unavailable")?;
    let mut fields = rest.split_whitespace();
    let state = fields
        .next()
        .and_then(|s| s.chars().next())
        .context("process state unavailable")?;
    let parent = fields
        .next()
        .context("process parent unavailable")?
        .parse()?;
    Ok(Some(Process { pid, parent, state }))
}

fn pids() -> Result<Vec<i32>> {
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        if let Ok(pid) = entry?.file_name().to_string_lossy().parse::<i32>() {
            pids.push(pid);
        }
    }
    Ok(pids)
}

/// The kernel's real, effective, saved and filesystem UIDs.
fn uids(pid: i32) -> Result<Option<Vec<u32>>> {
    // /proc/PID ownership changes to root for non-dumpable processes.
    // The native launcher deliberately sets PR_SET_DUMPABLE=0, so inspect
    // the kernel's UID fields, never the directory's metadata owner.
    match std::fs::read_to_string(format!("/proc/{pid}/status")) {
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
            Ok(Some(uids))
        }
        Err(e) if process_gone(&e) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn native_processes() -> Result<Vec<Process>> {
    let mut natives = Vec::new();
    for pid in pids()? {
        if let Some(uids) = uids(pid)?
            && uids.contains(&crate::subscription::Identity::NATIVE.run_as)
            && let Some(process) = process(pid)?
        {
            natives.push(process);
        }
    }
    Ok(natives)
}

/// Reaps `pid` if it is this process's exited child; anything else is left alone.
pub(super) fn reap(pid: i32) -> Result<()> {
    let mut status = 0;
    if unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } < 0 {
        let error = std::io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(libc::ECHILD | libc::EINTR)) {
            return Err(error.into());
        }
    }
    Ok(())
}

/// What one attempt to release this supervisor's own tmux server found.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Release {
    /// No native process remains; nothing to release.
    Clear,
    /// The empty server was stopped through its own socket and reaped; the
    /// native zombies it held are now the controller's children.
    Released { server: i32 },
    /// Cleanup cannot finish yet: a bounded diagnostic of the first obstacle.
    Blocked(String),
}

const SHOWN: usize = 3;
fn listed(pids: &[i32]) -> String {
    let mut text = pids
        .iter()
        .take(SHOWN)
        .map(i32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if pids.len() > SHOWN {
        text.push_str(&format!(" and {} more", pids.len() - SHOWN));
    }
    text
}

async fn tmux(tmux: &Path, socket: &Path, args: &[&str]) -> Result<std::process::Output> {
    Ok(tokio::process::Command::new(tmux)
        .arg("-S")
        .arg(socket)
        .args(args)
        .output()
        .await?)
}

/// Stops the tmux server on `socket` when it is empty and holds the remaining
/// native processes as zombies, which only their parent can reap.
///
/// Only the server behind this supervisor's own socket is addressed, and only
/// when it has no session, every remaining native process is its zombie and
/// none of its children is alive. Once the server has exited the zombies are
/// reparented to the controller (PID 1 of the container), which reaps them.
pub(super) async fn release(
    tmux_path: &Path,
    socket: &Path,
    natives: &[Process],
) -> Result<Release> {
    if natives.is_empty() {
        return Ok(Release::Clear);
    }
    let blocked = |text: String| Ok(Release::Blocked(format!("native stop pending: {text}")));
    if let Some(live) = natives.iter().find(|p| !p.zombie()) {
        return blocked(format!(
            "native PID {} is still running (state {}, parent PID {}) after SIGKILL; inspect /proc/{}/status",
            live.pid, live.state, live.parent, live.pid
        ));
    }
    let sessions = tmux(
        tmux_path,
        socket,
        &["list-sessions", "-F", "#{session_name}"],
    )
    .await?;
    if !sessions.status.success() {
        let parents = natives.iter().map(|p| p.parent).collect::<Vec<_>>();
        return blocked(format!(
            "native zombie PIDs {} are held by parent PIDs {}, and this supervisor has no tmux server to stop; their parents must reap them",
            listed(&natives.iter().map(|p| p.pid).collect::<Vec<_>>()),
            listed(&parents)
        ));
    }
    let count = std::str::from_utf8(&sessions.stdout)?.lines().count();
    let output = tmux(tmux_path, socket, &["display-message", "-p", "#{pid}"]).await?;
    ensure!(output.status.success(), "tmux server PID unavailable");
    let server: i32 = std::str::from_utf8(&output.stdout)?.trim().parse()?;
    if count != 0 {
        return blocked(format!(
            "this supervisor's tmux server PID {server} still has {count} session(s), which are never torn down here"
        ));
    }
    let owner = uids(server)?.context("tmux server vanished")?;
    if owner[1] != unsafe { libc::geteuid() } {
        return blocked(format!(
            "tmux server PID {server} on this supervisor's socket is not owned by the controller"
        ));
    }
    if let Some(other) = natives.iter().find(|p| p.parent != server) {
        return blocked(format!(
            "native zombie PID {} is held by PID {}, not by this supervisor's tmux server PID {server}; that parent must reap it",
            other.pid, other.parent
        ));
    }
    let mut live = Vec::new();
    for pid in pids()? {
        if let Some(child) = process(pid)?
            && child.parent == server
            && !child.zombie()
        {
            live.push(child.pid);
        }
    }
    if !live.is_empty() {
        return blocked(format!(
            "this supervisor's empty tmux server PID {server} still runs child PIDs {}",
            listed(&live)
        ));
    }
    let killed = tmux(tmux_path, socket, &["kill-server"]).await?;
    ensure!(killed.status.success(), "tmux server stop failed");
    // Bounded: a server that has not exited yet is retried on the next pass.
    // An exited server has already handed its children to the controller.
    for _ in 0..100 {
        match process(server)? {
            None => return Ok(Release::Released { server }),
            Some(p) if p.zombie() => {
                reap(server)?;
                return Ok(Release::Released { server });
            }
            Some(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
        }
    }
    blocked(format!(
        "tmux server PID {server} did not exit after kill-server; retrying"
    ))
}

impl Controller {
    pub(super) fn kill_native(&self) -> Result<()> {
        if !self.identity.drop_privileges {
            return Ok(());
        }
        for native in native_processes()? {
            let pid = native.pid;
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
            reap(pid)?;
        }
        Ok(())
    }
    pub async fn stop_proven(&self) -> Result<bool> {
        ensure!(!self.exists().await?, "tmux session still exists");
        Ok(!self.identity.drop_privileges || native_processes()?.is_empty())
    }
    /// Kills and reaps the native processes, then proves the stop. A native
    /// zombie held by this supervisor's own empty tmux server is released by
    /// stopping that server; anything else leaves `stop_pending` set.
    pub(super) async fn native_stopped(&mut self) -> Result<bool> {
        self.kill_native()?;
        if self.stop_proven().await? {
            self.stop_pending = None;
            return Ok(true);
        }
        let natives = native_processes()?;
        let socket = self.config.root.join("tmux.sock");
        match release(&self.config.tmux, &socket, &natives).await? {
            Release::Released { server } => {
                eprintln!(
                    "Supervisor stop: stopped its empty tmux server PID {server}, which held native zombie PIDs {}",
                    listed(&natives.iter().map(|p| p.pid).collect::<Vec<_>>())
                );
                self.stop_pending = None;
            }
            Release::Clear => self.stop_pending = None,
            Release::Blocked(diagnostic) => {
                self.stop_pending = Some(diagnostic);
                return Ok(false);
            }
        }
        // The reparented zombies are the controller's children now.
        self.kill_native()?;
        let proven = self.stop_proven().await?;
        if !proven {
            self.stop_pending = Some("native stop pending: native processes remain after the tmux server stopped; retrying".into());
        }
        Ok(proven)
    }
}

#[cfg(test)]
#[path = "../../tests/supervisor_session/native_zombies.rs"]
mod tests;
