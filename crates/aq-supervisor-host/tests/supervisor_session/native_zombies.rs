//! A stopping supervisor whose own empty tmux server holds a native zombie
//! (deployment b8397fb0): the controller stops that server through its own
//! socket and reaps the zombie. A live session, a live process or a zombie
//! of any other parent is never torn down; it yields a bounded diagnostic.
use super::{Process, Release, pids, process, reap, release};
use std::{
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const TMUX: &str = "/usr/bin/tmux";

/// The controller is PID 1 of its container, so the zombies of an exited
/// server reach it. Without a private PID namespace (it needs
/// CAP_SYS_ADMIN), a child subreaper gives this test process that role.
fn adopt_orphans() {
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
        0
    );
}

fn tmux(socket: &Path, args: &[&str]) -> std::process::Output {
    Command::new(TMUX)
        .arg("-S")
        .arg(socket)
        .args(args)
        .output()
        .unwrap()
}

fn answers(socket: &Path) -> bool {
    tmux(socket, &["list-sessions"]).status.success()
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The incident's state: a tmux server with no session that is the parent of
/// an exited, unreaped child. The child exits before tmux installs its
/// SIGCHLD handler, so tmux never reaps it.
struct Zombie {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    server: Child,
    zombie: i32,
}
fn empty_server_with_zombie() -> Zombie {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("tmux.sock");
    let mut command = Command::new(TMUX);
    command
        .arg("-D")
        .arg("-S")
        .arg(&socket)
        .args(["-f", "/dev/null"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            let child = libc::fork();
            if child == 0 {
                libc::_exit(0);
            }
            if child < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Wait for the exit without reaping it (WNOWAIT).
            let mut info: libc::siginfo_t = std::mem::zeroed();
            if libc::waitid(
                libc::P_PID,
                child as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let server = command.spawn().unwrap();
    until("the tmux server", || answers(&socket));
    let pid = server.id() as i32;
    let zombies = pids()
        .unwrap()
        .into_iter()
        .filter_map(|p| process(p).unwrap())
        .filter(|p| p.parent == pid)
        .collect::<Vec<_>>();
    assert_eq!(zombies.len(), 1, "{zombies:?}");
    assert_eq!(zombies[0].state, 'Z');
    Zombie {
        zombie: zombies[0].pid,
        _dir: dir,
        socket,
        server,
    }
}
impl Zombie {
    fn natives(&self) -> Vec<Process> {
        vec![process(self.zombie).unwrap().unwrap()]
    }
    fn release(mut self) {
        tmux(&self.socket, &["kill-server"]);
        self.server.wait().unwrap();
        until("the zombie's new parent", || {
            process(self.zombie)
                .unwrap()
                .is_none_or(|p| p.parent == std::process::id() as i32)
        });
        reap(self.zombie).unwrap();
    }
}

#[tokio::test]
async fn stops_its_empty_server_and_reaps_the_zombie_and_a_repeated_stop_finishes() {
    adopt_orphans();
    let fixture = empty_server_with_zombie();
    let natives = fixture.natives();
    let server = fixture.server.id() as i32;
    let outcome = release(Path::new(TMUX), &fixture.socket, &natives)
        .await
        .unwrap();
    assert_eq!(outcome, Release::Released { server });
    // The server exited and was reaped by its parent (the controller's role).
    assert_eq!(process(server).unwrap(), None);
    assert!(!answers(&fixture.socket));
    // Its zombie is now the controller's child, which kill_native reaps.
    let orphan = process(fixture.zombie).unwrap().unwrap();
    assert_eq!(orphan.state, 'Z');
    assert_eq!(orphan.parent, std::process::id() as i32);

    // An interrupted stop that comes back before the reap gets a bounded
    // diagnostic, starts no server and touches nothing.
    let Release::Blocked(pending) = release(Path::new(TMUX), &fixture.socket, &[orphan])
        .await
        .unwrap()
    else {
        panic!("a stale native list must not count as released");
    };
    assert!(pending.contains(&fixture.zombie.to_string()), "{pending}");
    assert!(pending.len() < 300, "{pending}");
    assert!(!answers(&fixture.socket));
    // The repeated pass reaps (kill_native) and then finds nothing left.
    reap(fixture.zombie).unwrap();
    assert_eq!(process(fixture.zombie).unwrap(), None);
    let outcome = release(Path::new(TMUX), &fixture.socket, &[]).await;
    assert_eq!(outcome.unwrap(), Release::Clear);
    std::mem::forget(fixture.server);
}

#[tokio::test]
async fn a_replacement_can_reuse_the_socket_and_survives_a_stale_cleanup_retry() {
    adopt_orphans();
    let fixture = empty_server_with_zombie();
    let old = fixture.natives();
    let socket = &fixture.socket;
    let outcome = release(Path::new(TMUX), socket, &old).await.unwrap();
    assert_eq!(
        outcome,
        Release::Released {
            server: fixture.server.id() as i32
        }
    );
    reap(fixture.zombie).unwrap();
    assert_eq!(process(fixture.zombie).unwrap(), None);

    let started = tmux(
        socket,
        &[
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            "aq-supervisor",
            "sleep 60",
        ],
    );
    assert!(started.status.success());
    let pid = tmux(socket, &["display-message", "-p", "#{pid}"]);
    let replacement: i32 = std::str::from_utf8(&pid.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let outcome = release(Path::new(TMUX), socket, &old).await.unwrap();
    let alive = tmux(socket, &["has-session", "-t", "aq-supervisor"])
        .status
        .success();
    tmux(socket, &["kill-server"]);
    until("replacement exit", || {
        reap(replacement).unwrap();
        process(replacement).unwrap().is_none()
    });
    assert!(matches!(outcome, Release::Blocked(_)));
    assert!(alive);
}

#[tokio::test]
async fn never_tears_down_a_live_session() {
    adopt_orphans();
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("tmux.sock");
    let started = tmux(
        &socket,
        &[
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            "aq-supervisor",
            "sleep 600",
        ],
    );
    assert!(started.status.success());
    let output = tmux(&socket, &["display-message", "-p", "#{pid}|#{pane_pid}"]);
    let text = String::from_utf8(output.stdout).unwrap();
    let (server, pane) = text.trim().split_once('|').unwrap();
    let (server, pane): (i32, i32) = (server.parse().unwrap(), pane.parse().unwrap());
    // Even a native list that claims the pane is a zombie of this server.
    let claimed = Process {
        pid: pane,
        parent: server,
        state: 'Z',
    };
    let Release::Blocked(pending) = release(Path::new(TMUX), &socket, &[claimed]).await.unwrap()
    else {
        panic!("a server with a session must never be stopped");
    };
    assert!(pending.contains("1 session(s)"), "{pending}");
    assert!(
        tmux(&socket, &["has-session", "-t", "aq-supervisor"])
            .status
            .success()
    );
    assert_eq!(process(pane).unwrap().unwrap().parent, server);
    tmux(&socket, &["kill-server"]);
    until("the daemon to exit", || {
        reap(server).unwrap();
        process(server)
            .unwrap()
            .is_none_or(|p| p.parent != std::process::id() as i32)
    });
}

#[tokio::test]
async fn keeps_the_server_while_native_work_lives_or_another_parent_holds_it() {
    adopt_orphans();
    let fixture = empty_server_with_zombie();
    let mut natives = fixture.natives();
    // A native process that is still running.
    natives.push(process(std::process::id() as i32).unwrap().unwrap());
    let Release::Blocked(pending) = release(Path::new(TMUX), &fixture.socket, &natives)
        .await
        .unwrap()
    else {
        panic!("live native work must block the release");
    };
    assert!(pending.contains("still running"), "{pending}");
    assert!(answers(&fixture.socket));

    // A native zombie of a parent other than this supervisor's server.
    let mut other = Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let pid = other.id() as i32;
    until("the other zombie", || {
        process(pid).unwrap().is_some_and(|p| p.state == 'Z')
    });
    let mut natives = fixture.natives();
    natives.push(process(pid).unwrap().unwrap());
    let Release::Blocked(pending) = release(Path::new(TMUX), &fixture.socket, &natives)
        .await
        .unwrap()
    else {
        panic!("another parent's zombie must block the release");
    };
    assert!(
        pending.contains(&format!("native zombie PID {pid}")),
        "{pending}"
    );
    assert!(answers(&fixture.socket));
    other.wait().unwrap();

    // No server on this supervisor's socket: another server is never sought.
    let dir = tempfile::tempdir().unwrap();
    let Release::Blocked(pending) = release(
        Path::new(TMUX),
        &dir.path().join("none.sock"),
        &fixture.natives(),
    )
    .await
    .unwrap() else {
        panic!("no server, nothing to release");
    };
    assert!(pending.contains("no tmux server"), "{pending}");
    assert!(answers(&fixture.socket));
    fixture.release();
}
