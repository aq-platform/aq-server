//! Disk reclaim: a separate request type in the existing spool, as
//! [`crate::repositories`] is. The server orders one when the host's disk is
//! below its Setting. The host deletes only what its own `[reclaim]` section
//! names and what the rules here call safe, and answers with what it freed
//! and what it left. No path and no command crosses the spool: the request
//! carries the policy numbers (from the server's Settings) and nothing else.
//!
//! What is safe:
//!
//! - **Generic database dumps** (`*.dump`, at most two levels under a `dump_dirs`
//!   entry) beyond the newest `dumps_kept` of that entry. Release-script dumps
//!   use separate periodic retention that protects current/fallback journals.
//! - **Build folders**: `<worktree_roots entry>/<worktree>/target` that cargo
//!   made (it holds `CACHEDIR.TAG`), when the worktree is finished. A worktree
//!   is live, and nothing under it is touched, when its build folder was
//!   written within `old_secs`, when a running process has its working
//!   directory or its executable under it, or when `live_paths` names it (the
//!   host's own listing of what running containers use). When `live_paths` is
//!   configured and fails, no build folder is deleted.
//! - **Images**: whatever the host's `images` command removes; `{old_hours}`
//!   in its arguments is replaced by the age from the request.
use crate::spool::{Spool, read_bounded};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

mod predeploy;

const EXTENSION: &str = "reclaim";
/// Entries a receipt lists of what was freed and of what was left; the rest
/// is counted. Keeps the receipt inside the spool's file bound.
const LISTED: usize = 40;

/// `[reclaim]` in the host file: where this host keeps what may be deleted.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// A path on the filesystem to free; its free space is in the receipt.
    pub volume: PathBuf,
    /// Host home filesystem (sampled here, outside the server container).
    #[serde(default = "home_volume")]
    pub home_volume: PathBuf,
    /// Release-script configuration; supplies backups_dir, state_dir,
    /// scripts_dir and server_lock for protected pre-deploy dump retention.
    pub predeploy_config: Option<PathBuf>,
    /// Directories whose children are worktrees.
    #[serde(default)]
    pub worktree_roots: Vec<PathBuf>,
    /// Directories of pre-deploy database dumps.
    #[serde(default)]
    pub dump_dirs: Vec<PathBuf>,
    /// Removes old images; an argument vector, no shell.
    pub images: Option<Vec<String>>,
    /// Prints one absolute path per line that running containers use (compose
    /// project directories, bind mount sources); an argument vector, no shell.
    pub live_paths: Option<Vec<String>>,
}
impl Config {
    pub fn validate(&self) -> Result<(), String> {
        let paths = [&self.volume, &self.home_volume]
            .into_iter()
            .chain(self.predeploy_config.iter())
            .chain(&self.worktree_roots)
            .chain(&self.dump_dirs);
        if paths.into_iter().any(|p| !p.is_absolute()) {
            return Err("reclaim paths must be absolute".into());
        }
        // A container that runs a binary out of a build folder shows no host
        // path in /proc, so only the host's own listing can protect it.
        if !self.worktree_roots.is_empty() && self.live_paths.is_none() {
            return Err("reclaim.worktree_roots needs reclaim.live_paths".into());
        }
        for (name, command) in [("images", &self.images), ("live_paths", &self.live_paths)] {
            if command
                .as_ref()
                .is_some_and(|c| c.first().is_none_or(String::is_empty))
            {
                return Err(format!("reclaim.{name} is an empty command"));
            }
        }
        Ok(())
    }
}

fn home_volume() -> PathBuf {
    "/home".into()
}

fn predeploy_kept() -> u64 {
    5
}

/// Host filesystem sample shared with the server via its existing spool.
#[derive(Debug, Serialize, Deserialize)]
pub struct HomeDisk {
    pub free_bytes: u64,
    pub observed_at_ms: i64,
}

pub fn home_disk(spool: &Path) -> io::Result<HomeDisk> {
    Ok(serde_json::from_slice(&read_bounded(
        &spool.join("status/home-disk.json"),
    )?)?)
}

/// The server's order: `<spool>/requests/<operation_id>.reclaim`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub operation_id: Uuid,
    /// Unix seconds after which the host does not start it.
    pub expires: u64,
    /// Dumps kept in each dump directory, newest first; 0 deletes none.
    pub dumps_kept: u64,
    /// Periodic retention of release-script dumps, independent of disk pressure.
    #[serde(default = "predeploy_kept")]
    pub predeploy_dumps_kept: u64,
    /// How long a build folder must be idle, and how old an image must be; 0
    /// deletes neither.
    pub old_secs: u64,
}

/// One thing freed or left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// `dump`, `build_folder` or `images`.
    pub kind: String,
    /// A path, or for images the command.
    pub what: String,
    /// Allocated bytes, when the host measured them.
    pub bytes: Option<u64>,
    /// For something left: why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// The host's answer: `<spool>/receipts/<operation_id>.reclaim`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub operation_id: Uuid,
    /// Why nothing was done (`not_configured`); absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub free_before_bytes: u64,
    pub free_after_bytes: u64,
    pub freed_bytes: u64,
    pub freed: Vec<Item>,
    pub left: Vec<Item>,
    /// Entries beyond the listed ones.
    pub freed_unlisted: u64,
    pub left_unlisted: u64,
    pub finished_at_ms: i64,
}

fn file(spool_dir: &Path, folder: &str, operation: Uuid) -> PathBuf {
    spool_dir
        .join(folder)
        .join(format!("{operation}.{EXTENSION}"))
}

fn write(path: &Path, value: &impl Serialize) -> io::Result<()> {
    use io::Write;
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    let temp = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let mut f = fs::File::create(&temp)?;
    f.write_all(&serde_json::to_vec(value)?)?;
    f.sync_all()?;
    fs::rename(temp, path)
}

/// The server's side: queue an order for the host.
pub fn order(spool_dir: &Path, request: &Request) -> io::Result<()> {
    write(&file(spool_dir, "requests", request.operation_id), request)
}

/// The server's side: the host's answer, if there is one.
pub fn receipt(spool_dir: &Path, operation: Uuid) -> io::Result<Option<Receipt>> {
    let bytes = match read_bounded(&file(spool_dir, "receipts", operation)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let receipt: Receipt = serde_json::from_slice(&bytes)?;
    if receipt.operation_id != operation {
        return Err(io::Error::other("reclaim receipt mismatch"));
    }
    Ok(Some(receipt))
}

/// Allocated bytes under `path`, without following symlinks.
fn allocated(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    let own = meta.blocks().saturating_mul(512);
    if !meta.is_dir() {
        return own;
    }
    let children = fs::read_dir(path).into_iter().flatten().flatten();
    own.saturating_add(children.map(|e| allocated(&e.path())).sum::<u64>())
}

// The statvfs field types differ by platform.
#[allow(clippy::unnecessary_cast)]
fn free_bytes(path: &Path) -> u64 {
    nix::sys::statvfs::statvfs(path).map_or(0, |s| {
        (s.blocks_available() as u64).saturating_mul(s.fragment_size() as u64)
    })
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::symlink_metadata(path).ok()?.modified().ok()
}

/// Real directories directly under `dir`.
fn directories(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    let mut found: Vec<PathBuf> = entries
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

/// The working directory and the executable of every process this user can
/// read. Another user's process is not seen; the idle time still covers it.
fn process_paths() -> Vec<PathBuf> {
    let entries = fs::read_dir("/proc").into_iter().flatten().flatten();
    entries
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .bytes()
                .all(|b| b.is_ascii_digit())
        })
        .flat_map(|e| [e.path().join("cwd"), e.path().join("exe")])
        .filter_map(|link| fs::read_link(link).ok())
        .collect()
}

/// What keeps worktrees live besides their own age.
#[derive(Debug)]
pub struct Live {
    /// Paths of running processes: a worktree that contains one is live.
    pub processes: Vec<PathBuf>,
    /// Paths running containers use: a worktree that contains one, or lies
    /// under one, is live. `Err` when the host's listing failed.
    pub containers: Result<Vec<PathBuf>, String>,
}

impl Default for Live {
    fn default() -> Self {
        Self {
            processes: Vec::new(),
            containers: Ok(Vec::new()),
        }
    }
}

/// Why `worktree` is live, or `None` when its build folder may go.
fn live(
    worktree: &Path,
    target: &Path,
    old: Duration,
    now: SystemTime,
    live: &Live,
) -> Option<String> {
    let containers = match &live.containers {
        Ok(paths) => paths,
        Err(error) => return Some(format!("the live path listing failed: {error}")),
    };
    if let Some(used) = containers
        .iter()
        .find(|p| p.starts_with(worktree) || worktree.starts_with(p))
    {
        return Some(format!("a running container uses {}", used.display()));
    }
    if let Some(used) = live.processes.iter().find(|p| p.starts_with(worktree)) {
        return Some(format!("a running process uses {}", used.display()));
    }
    // Cargo adds and removes entries two levels down (debug/deps, debug/build),
    // which moves those directories' times.
    let mut written = vec![target.to_owned()];
    for profile in directories(target) {
        written.extend(directories(&profile));
        written.push(profile);
    }
    let newest = written.iter().filter_map(|p| modified(p)).max()?;
    let idle = now.duration_since(newest).unwrap_or_default();
    (idle < old).then(|| format!("built {} minutes ago", idle.as_secs() / 60))
}

fn item(kind: &str, what: &Path, bytes: Option<u64>, why: Option<String>) -> Item {
    Item {
        kind: kind.into(),
        what: what.display().to_string(),
        bytes,
        why,
    }
}

fn delete(kind: &str, path: &Path, remove: fn(&Path) -> io::Result<()>) -> Result<Item, Item> {
    let bytes = Some(allocated(path));
    match remove(path) {
        Ok(()) => Ok(item(kind, path, bytes, None)),
        Err(error) => Err(item(kind, path, bytes, Some(error.to_string()))),
    }
}

/// The dumps and build folders of one order: deletes what is safe and lists
/// the rest. `live_now` is what the host saw running when it read the order.
pub fn files(config: &Config, request: &Request, now: SystemTime, live_now: &Live) -> Receipt {
    let (mut freed, mut left) = (Vec::new(), Vec::new());
    let mut record = |outcome: Result<Item, Item>| match outcome {
        Ok(item) => freed.push(item),
        Err(item) => left.push(item),
    };
    for dir in &config.dump_dirs {
        let mut dumps: Vec<(SystemTime, PathBuf)> = std::iter::once(dir.clone())
            .chain(directories(dir))
            .flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "dump"))
            .filter(|p| !predeploy::is_dump(p))
            .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
            .filter_map(|p| Some((modified(&p)?, p)))
            .collect();
        dumps.sort_by(|a, b| b.cmp(a));
        let beyond = match request.dumps_kept {
            0 => dumps.len(),
            kept => usize::try_from(kept).unwrap_or(usize::MAX),
        };
        for (_, path) in dumps.iter().skip(beyond) {
            record(delete("dump", path, |p| fs::remove_file(p)));
        }
    }
    if let Some(path) = &config.predeploy_config {
        match predeploy::prune(path, request.predeploy_dumps_kept.max(1)) {
            Ok(items) => {
                for entry in items {
                    record(entry);
                }
            }
            Err(error) => record(Err(item("dump", path, None, Some(error.to_string())))),
        }
    }
    let old = Duration::from_secs(request.old_secs);
    for root in &config.worktree_roots {
        for worktree in directories(root) {
            let target = worktree.join("target");
            let cargo_made = fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir())
                && target.join("CACHEDIR.TAG").is_file();
            if !cargo_made {
                continue;
            }
            let why = match request.old_secs {
                0 => Some("build folders are not reclaimed (reclaim_old_ms is 0)".to_owned()),
                _ => live(&worktree, &target, old, now, live_now),
            };
            record(match why {
                Some(why) => Err(item("build_folder", &target, None, Some(why))),
                None => delete("build_folder", &target, |p| fs::remove_dir_all(p)),
            });
        }
    }
    let unlisted = |list: &mut Vec<Item>| {
        let extra = list.len().saturating_sub(LISTED);
        list.truncate(LISTED);
        extra as u64
    };
    let freed_bytes = freed.iter().filter_map(|i| i.bytes).sum();
    // The largest first, so what a cut list drops matters least.
    freed.sort_by_key(|i| std::cmp::Reverse(i.bytes));
    Receipt {
        operation_id: request.operation_id,
        freed_bytes,
        freed_unlisted: unlisted(&mut freed),
        left_unlisted: unlisted(&mut left),
        freed,
        left,
        ..Receipt::default()
    }
}

/// Runs one of the host's own commands; its output, or why it failed.
async fn run(argv: &[String], timeout: Duration) -> Result<String, String> {
    let mut command = tokio::process::Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let out = tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| format!("no answer in {} s", timeout.as_secs()))?
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let error = String::from_utf8_lossy(&out.stderr);
    let tail: String = error.trim().chars().rev().take(200).collect();
    Err(format!(
        "{}: {}",
        out.status,
        crate::output::redact(&tail.chars().rev().collect::<String>(), &[])
    ))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

async fn carry_out(config: &Config, request: &Request, timeout: Duration) -> Receipt {
    let free_before_bytes = free_bytes(&config.volume);
    let containers = match &config.live_paths {
        Some(argv) => run(argv, timeout).await.map(|out| {
            out.lines()
                .map(|l| PathBuf::from(l.trim()))
                .filter(|p| p.is_absolute())
                .collect()
        }),
        None => Ok(Vec::new()),
    };
    let (files_config, files_request) = (config.clone(), request.clone());
    let scan = tokio::task::spawn_blocking(move || {
        let live_now = Live {
            processes: process_paths(),
            containers,
        };
        files(&files_config, &files_request, SystemTime::now(), &live_now)
    });
    let mut receipt = scan.await.unwrap_or_else(|_| Receipt {
        operation_id: request.operation_id,
        error: Some("the file scan stopped".into()),
        ..Receipt::default()
    });
    if let Some(argv) = config.images.as_ref().filter(|_| request.old_secs > 0) {
        let hours = (request.old_secs / 3600).max(1).to_string();
        let argv: Vec<String> = argv
            .iter()
            .map(|a| a.replace("{old_hours}", &hours))
            .collect();
        let (list, why) = match run(&argv, timeout).await {
            Ok(_) => (&mut receipt.freed, None),
            Err(error) => (&mut receipt.left, Some(error)),
        };
        list.push(Item {
            kind: "images".into(),
            what: argv.join(" "),
            bytes: None,
            why,
        });
    }
    receipt.free_before_bytes = free_before_bytes;
    receipt.free_after_bytes = free_bytes(&config.volume);
    receipt
}

/// The host's side: carries out the orders waiting in the spool, each once.
/// A host without a `[reclaim]` section answers `not_configured`.
pub async fn reclaim_waiting(
    spool: &Spool,
    config: Option<&Config>,
    command_timeout: Duration,
) -> io::Result<()> {
    if let Some(config) = config {
        let stats = nix::sys::statvfs::statvfs(&config.home_volume)?;
        write(
            &spool.dir.join("status/home-disk.json"),
            &HomeDisk {
                free_bytes: stats
                    .blocks_available()
                    .saturating_mul(stats.fragment_size()),
                observed_at_ms: i64::try_from(now_secs() * 1000).unwrap_or(i64::MAX),
            },
        )?;
    }
    let dir = spool.dir.join("requests");
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) != Some(EXTENSION) {
            continue;
        }
        let request = read_bounded(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Request>(&bytes).ok())
            .filter(|r| path == file(&spool.dir, "requests", r.operation_id));
        let Some(request) = request else { continue };
        let answer = file(&spool.dir, "receipts", request.operation_id);
        if !answer.try_exists()? && now_secs() < request.expires {
            let mut receipt = match config {
                Some(config) => carry_out(config, &request, command_timeout).await,
                None => Receipt {
                    operation_id: request.operation_id,
                    error: Some("not_configured".into()),
                    ..Receipt::default()
                },
            };
            receipt.finished_at_ms = i64::try_from(now_secs() * 1000).unwrap_or(i64::MAX);
            tracing::info!(operation = %request.operation_id, freed_bytes = receipt.freed_bytes,
                freed = receipt.freed.len(), left = receipt.left.len(), error = ?receipt.error, "disk reclaim");
            // The server closes one order before it writes the next, so it has
            // read (or given up on) every earlier answer: only the newest stays.
            let answers = fs::read_dir(spool.dir.join("receipts"));
            for old in answers.into_iter().flatten().flatten() {
                if old.path().extension().and_then(|s| s.to_str()) == Some(EXTENSION) {
                    let _ = fs::remove_file(old.path());
                }
            }
            write(&answer, &receipt)?;
        }
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(86_400);

    fn fill(path: &Path, bytes: usize, written: SystemTime) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![7_u8; bytes]).unwrap();
        fs::File::open(path).unwrap().set_modified(written).unwrap();
    }

    /// A worktree with a cargo build folder last written at `built`.
    fn worktree(root: &Path, name: &str, built: SystemTime) -> PathBuf {
        let worktree = root.join(name);
        fill(&worktree.join("src/lib.rs"), 64, built);
        fill(&worktree.join("target/CACHEDIR.TAG"), 43, built);
        fill(
            &worktree.join("target/debug/deps/libaq.rlib"),
            256 * 1024,
            built,
        );
        for dir in ["target/debug/deps", "target/debug", "target"] {
            let dir = fs::File::open(worktree.join(dir)).unwrap();
            dir.set_modified(built).unwrap();
        }
        worktree
    }

    fn config(volume: &Path) -> Config {
        Config {
            volume: volume.into(),
            home_volume: volume.into(),
            predeploy_config: None,
            worktree_roots: vec![volume.join("wt")],
            dump_dirs: vec![volume.join("backups"), volume.join("operations")],
            images: None,
            live_paths: None,
        }
    }

    fn request(dumps_kept: u64, old_secs: u64) -> Request {
        Request {
            operation_id: Uuid::new_v4(),
            expires: now_secs() + 600,
            dumps_kept,
            predeploy_dumps_kept: 5,
            old_secs,
        }
    }

    /// Plan task R34's acceptance: a filled volume is freed, and nothing
    /// under a live worktree is touched.
    #[test]
    fn a_filled_volume_is_freed_and_no_live_worktree_is_touched() {
        let volume = tempfile::tempdir().unwrap();
        let (root, now) = (volume.path(), SystemTime::now());
        let old = now - 3 * DAY;
        let finished = worktree(&root.join("wt"), "finished", old);
        let building = worktree(&root.join("wt"), "building", now);
        let running = worktree(&root.join("wt"), "running", old);
        let stack = worktree(&root.join("wt"), "live-stack", old);
        // A directory named target that cargo did not make is source, not a build.
        fill(&root.join("wt/plain/target/notes.md"), 64, old);
        for age in 1..=5 {
            let at = now - age * DAY;
            fill(
                &root.join(format!("backups/before-{age}.dump")),
                128 * 1024,
                at,
            );
            fill(
                &root.join(format!("operations/{age}/before-migration.dump")),
                64 * 1024,
                at,
            );
        }
        fill(&root.join("backups/notes.txt"), 64, old);
        let live_now = Live {
            processes: vec![running.join("target/debug/aq-server"), "/".into()],
            containers: Ok(vec![stack.join("deploy")]),
        };
        let free_at_first = allocated(root);

        let receipt = files(&config(root), &request(2, DAY.as_secs()), now, &live_now);

        assert!(!finished.join("target").exists());
        assert!(
            finished.join("src/lib.rs").exists(),
            "only the build folder goes"
        );
        for (kept, why) in [
            (&building, "built 0 minutes ago"),
            (&running, "a running process uses"),
            (&stack, "a running container uses"),
        ] {
            assert!(
                kept.join("target/debug/deps/libaq.rlib").exists(),
                "{kept:?}"
            );
            let left = receipt
                .left
                .iter()
                .find(|i| i.what.starts_with(&kept.display().to_string()));
            let left = left.unwrap_or_else(|| panic!("{kept:?} is not reported as left"));
            assert!(left.why.as_deref().unwrap().starts_with(why), "{left:?}");
        }
        assert!(root.join("wt/plain/target/notes.md").exists());
        let dumps = |dir: &str| -> Vec<String> {
            let mut names: Vec<String> = directories(&root.join(dir))
                .into_iter()
                .chain([root.join(dir)])
                .flat_map(|d| fs::read_dir(d).unwrap().flatten())
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "dump"))
                .map(|p| p.strip_prefix(root).unwrap().display().to_string())
                .collect();
            names.sort();
            names
        };
        assert_eq!(
            dumps("backups"),
            ["backups/before-1.dump", "backups/before-2.dump"]
        );
        assert_eq!(
            dumps("operations"),
            [
                "operations/1/before-migration.dump",
                "operations/2/before-migration.dump"
            ]
        );
        assert!(root.join("backups/notes.txt").exists());
        assert_eq!(receipt.freed.len(), 7, "{:?}", receipt.freed);
        assert_eq!(
            receipt.freed[0].kind, "build_folder",
            "the largest is listed first"
        );
        assert!(receipt.freed_bytes >= 256 * 1024 + 3 * 128 * 1024 + 3 * 64 * 1024);
        assert!(free_at_first - allocated(root) >= receipt.freed_bytes);

        // A second order finds nothing more to free and leaves the same three.
        let again = files(&config(root), &request(2, DAY.as_secs()), now, &live_now);
        assert_eq!((again.freed_bytes, again.left.len()), (0, 3));
    }

    #[test]
    fn zero_switches_a_kind_off_and_a_failed_live_listing_keeps_every_build_folder() {
        let volume = tempfile::tempdir().unwrap();
        let (root, now) = (volume.path(), SystemTime::now());
        let finished = worktree(&root.join("wt"), "finished", now - 3 * DAY);
        // Generic retention must never bypass release-journal protection.
        let predeploy = root.join("backups/agent_q-before-1.dump");
        fill(&predeploy, 1024, now - 3 * DAY);
        fill(&root.join("backups/a.dump"), 1024, now - 2 * DAY);
        fill(&root.join("backups/b.dump"), 1024, now - DAY);
        let off = files(&config(root), &request(0, 0), now, &Live::default());
        assert!(off.freed.is_empty(), "{:?}", off.freed);
        assert!(
            off.left[0]
                .why
                .as_deref()
                .unwrap()
                .contains("reclaim_old_ms is 0")
        );
        let unknown = Live {
            processes: vec![],
            containers: Err("exit status: 1".into()),
        };
        let kept = files(&config(root), &request(1, 60), now, &unknown);
        assert!(finished.join("target/CACHEDIR.TAG").exists());
        assert!(
            kept.left[0]
                .why
                .as_deref()
                .unwrap()
                .contains("listing failed")
        );
        assert_eq!(
            kept.freed.len(),
            1,
            "the older dump still goes: {:?}",
            kept.freed
        );
        assert!(!root.join("backups/a.dump").exists() && root.join("backups/b.dump").exists());
        assert!(
            predeploy.exists(),
            "release-script dumps need protected retention"
        );
    }

    #[tokio::test]
    async fn an_order_is_carried_out_once_and_answered_in_the_spool() {
        let volume = tempfile::tempdir().unwrap();
        let root = volume.path();
        let spool = Spool::new(root.join("spool"));
        let old = SystemTime::now() - 3 * DAY;
        let finished = worktree(&root.join("wt"), "finished", old);
        let mounted = worktree(&root.join("wt"), "mounted", old);
        let mut config = config(root);
        assert!(config.validate().is_err(), "build folders need live_paths");
        config.live_paths = Some(vec!["echo".into(), mounted.display().to_string()]);
        config.images = Some(vec!["echo".into(), "until={old_hours}h".into()]);
        assert_eq!(config.validate(), Ok(()));
        let ordered = request(1, 2 * 3600);
        order(&spool.dir, &ordered).unwrap();
        assert!(
            spool.pending().unwrap().is_empty(),
            "not a restart or deploy"
        );
        assert_eq!(receipt(&spool.dir, ordered.operation_id).unwrap(), None);

        let minute = Duration::from_secs(60);
        reclaim_waiting(&spool, Some(&config), minute)
            .await
            .unwrap();
        let sample = home_disk(&spool.dir).unwrap();
        assert!(sample.free_bytes > 0 && sample.observed_at_ms > 0);
        let answer = receipt(&spool.dir, ordered.operation_id).unwrap().unwrap();
        assert!(!finished.join("target").exists() && mounted.join("target").exists());
        assert_eq!(answer.error, None);
        assert!(answer.free_after_bytes > 0 && answer.finished_at_ms > 0);
        let images = answer.freed.iter().find(|i| i.kind == "images").unwrap();
        assert_eq!(images.what, "echo until=2h");
        assert!(!file(&spool.dir, "requests", ordered.operation_id).exists());

        // The same order again, an expired order, and a host without the section.
        order(&spool.dir, &ordered).unwrap();
        let expired = Request {
            expires: 1,
            ..request(1, 60)
        };
        order(&spool.dir, &expired).unwrap();
        reclaim_waiting(&spool, Some(&config), minute)
            .await
            .unwrap();
        assert_eq!(
            receipt(&spool.dir, ordered.operation_id).unwrap(),
            Some(answer)
        );
        assert_eq!(receipt(&spool.dir, expired.operation_id).unwrap(), None);
        let unconfigured = request(1, 60);
        order(&spool.dir, &unconfigured).unwrap();
        reclaim_waiting(&spool, None, minute).await.unwrap();
        let refused = receipt(&spool.dir, unconfigured.operation_id)
            .unwrap()
            .unwrap();
        assert_eq!(refused.error.as_deref(), Some("not_configured"));
        assert_eq!(
            receipt(&spool.dir, ordered.operation_id).unwrap(),
            None,
            "only the newest answer stays in the spool"
        );
        assert!(
            fs::read_dir(root.join("spool/requests"))
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn this_process_is_among_the_running_ones() {
        let here = std::env::current_dir().unwrap();
        assert!(process_paths().contains(&here));
    }
}
