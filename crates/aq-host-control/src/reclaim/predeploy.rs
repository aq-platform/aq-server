//! Release-script dumps: share the deploy lock and retain rollback references.
use super::*;

#[derive(Deserialize)]
struct ReleasePaths {
    backups_dir: PathBuf,
    state_dir: PathBuf,
    scripts_dir: PathBuf,
    server_lock: PathBuf,
}

pub(super) fn is_dump(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("agent_q-before-"))
        .and_then(|n| n.strip_suffix(".dump"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) fn prune(config: &Path, kept: u64) -> io::Result<Vec<Result<Item, Item>>> {
    let paths: ReleasePaths =
        toml::from_str(&fs::read_to_string(config)?).map_err(io::Error::other)?;
    if [
        &paths.backups_dir,
        &paths.state_dir,
        &paths.scripts_dir,
        &paths.server_lock,
    ]
    .iter()
    .any(|p| !p.is_absolute())
    {
        return Err(io::Error::other("release paths must be absolute"));
    }
    // The release scripts use flock on this same file. A busy deploy defers
    // retention rather than letting a scan race backup creation or rollback.
    let lock = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.server_lock)?;
    lock.try_lock().map_err(io::Error::other)?;
    let mut revisions = Vec::new();
    for name in ["current", "fallback"] {
        let target = fs::read_link(paths.scripts_dir.join(name))?;
        let revision = target
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| crate::valid_commit(n))
            .ok_or_else(|| io::Error::other("invalid release script link"))?;
        revisions.push(revision.to_owned());
    }
    // A successful deploy whose script refresh failed can leave both links
    // on an older release. They cannot identify the live rollback pair.
    if revisions[0] == revisions[1] {
        return Err(io::Error::other(
            "current and fallback releases are ambiguous",
        ));
    }
    let mut protected = Vec::new();
    // Keep every backup associated with either release, including retries.
    // An unreadable journal defers pruning: it may contain a needed reference.
    for entry in fs::read_dir(paths.state_dir.join("operations"))? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let plan_path = entry.path().join("plan.json");
        if !plan_path.try_exists()? {
            continue;
        }
        let plan: serde_json::Value = serde_json::from_slice(&fs::read(plan_path)?)?;
        let target = plan["target"]
            .as_str()
            .ok_or_else(|| io::Error::other("release plan has no target"))?;
        if revisions
            .iter()
            .any(|r| r == target || plan["previous"].as_str() == Some(r))
        {
            let backup = entry.path().join("backup");
            if backup.try_exists()? {
                let path = PathBuf::from(fs::read_to_string(backup)?.trim());
                if path.try_exists()? {
                    protected.push(fs::canonicalize(path)?);
                }
            }
        }
    }
    let mut dumps = Vec::new();
    for entry in fs::read_dir(&paths.backups_dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && is_dump(&entry.path()) {
            dumps.push((entry.metadata()?.modified()?, entry.path()));
        }
    }
    dumps.sort_by(|a, b| b.cmp(a));
    Ok(dumps
        .into_iter()
        .skip(usize::try_from(kept.max(1)).unwrap_or(usize::MAX))
        .filter(|(_, p)| fs::canonicalize(p).is_ok_and(|p| !protected.contains(&p)))
        .map(|(_, p)| delete("dump", &p, |p| fs::remove_file(p)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn newest_n_and_current_and_previous_deploy_dumps_survive() {
        for keep in [1, 5] {
            let root = tempfile::tempdir().unwrap();
            let p = root.path();
            fs::create_dir(p.join("backups")).unwrap();
            fs::create_dir(p.join("scripts")).unwrap();
            for (name, revision, stamp) in [
                ("current", "a".repeat(40), 1),
                ("fallback", "b".repeat(40), 2),
            ] {
                symlink(&revision, p.join("scripts").join(name)).unwrap();
                let operation = p.join(format!("operations/{name}"));
                fs::create_dir_all(&operation).unwrap();
                fs::write(
                    operation.join("plan.json"),
                    serde_json::to_vec(&serde_json::json!({"target": revision})).unwrap(),
                )
                .unwrap();
                fs::write(
                    operation.join("backup"),
                    p.join(format!("backups/agent_q-before-{stamp}.dump"))
                        .to_str()
                        .unwrap(),
                )
                .unwrap();
            }
            for stamp in 1..=10 {
                let dump = p.join(format!("backups/agent_q-before-{stamp}.dump"));
                fs::write(&dump, [0; 32]).unwrap();
                fs::File::open(dump)
                    .unwrap()
                    .set_modified(UNIX_EPOCH + Duration::from_secs(stamp))
                    .unwrap();
            }
            fs::write(p.join("backups/manual.dump"), "manual").unwrap();
            let config = p.join("release.toml");
            fs::write(&config, format!("backups_dir = {0:?}\nstate_dir = {1:?}\nscripts_dir = {2:?}\nserver_lock = {3:?}\n", p.join("backups"), p, p.join("scripts"), p.join("server.lock"))).unwrap();
            let lock = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p.join("server.lock"))
                .unwrap();
            lock.lock().unwrap();
            assert!(prune(&config, keep).is_err(), "a deploy holds the lock");
            drop(lock);
            let result = prune(&config, keep).unwrap();
            assert!(result.iter().all(Result::is_ok));
            for stamp in 1..=10 {
                assert_eq!(
                    p.join(format!("backups/agent_q-before-{stamp}.dump"))
                        .exists(),
                    stamp <= 2 || stamp > 10 - keep,
                    "keep={keep}, stamp={stamp}"
                );
            }
            assert!(p.join("backups/manual.dump").exists());
            fs::remove_file(p.join("scripts/fallback")).unwrap();
            symlink("a".repeat(40), p.join("scripts/fallback")).unwrap();
            assert!(
                prune(&config, keep).is_err(),
                "ambiguous releases keep all dumps"
            );
            fs::remove_file(p.join("scripts/current")).unwrap();
            assert!(
                prune(&config, keep).is_err(),
                "unknown deploy keeps all dumps"
            );
        }
    }
}
