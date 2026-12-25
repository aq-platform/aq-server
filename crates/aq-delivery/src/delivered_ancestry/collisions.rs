//! Migration-number collisions between a retained task head and the latest
//! synced main (task 50bf8165).
//!
//! The patch read is `retained_head..main`. A catalog migration only the
//! retained head holds appears in it as a deletion (or a rename source); one
//! only main holds appears as a creation (or a rename or copy destination).
//! A number both sides use with different files is a collision that only a
//! source change on the task can repair: delivery reruns cannot. A patch this
//! reader cannot parse exactly proves nothing and is refused.
use super::{Intermediate, migration, transitions};
use serde::Serialize;
use std::collections::BTreeMap;

/// One migration number taken twice: once by the retained head, once by main.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MigrationCollision {
    pub number: u32,
    /// The migration only the retained head holds.
    pub head_path: String,
    /// The migration with the same number only main holds.
    pub main_path: String,
}

/// The migration-number collisions in the patch `retained_head..main`, by
/// number and path. Empty when the two sides use no number twice.
pub fn migration_collisions(patch: &[u8]) -> Result<Vec<MigrationCollision>, &'static str> {
    let parsed = transitions(patch, Intermediate::After).map_err(|(why, _)| why)?;
    let (mut head, mut main) = (
        BTreeMap::<u32, Vec<String>>::new(),
        BTreeMap::<u32, Vec<String>>::new(),
    );
    for (path, t) in &parsed.paths {
        let Some((number, _)) = migration(path) else {
            continue;
        };
        // `migration` accepts only UTF-8 paths.
        let path = String::from_utf8_lossy(path).into_owned();
        match (t.pre.present, t.post.present) {
            (true, false) => head.entry(number).or_default().push(path),
            (false, true) => main.entry(number).or_default().push(path),
            _ => {}
        }
    }
    Ok(paired(head, main))
}

/// The migration-number collisions between the complete migration listings of
/// the retained head and main (task a0e401db: a patch too large to read). As in
/// the patch, a path both listings hold is no collision, and only catalog
/// migration names count.
pub fn catalog_collisions(head: &[String], main: &[String]) -> Vec<MigrationCollision> {
    let numbered = |listing: &[String], other: &[String]| {
        let mut numbers = BTreeMap::<u32, Vec<String>>::new();
        for path in listing.iter().filter(|p| !other.contains(p)) {
            if let Some((number, _)) = migration(path.as_bytes()) {
                numbers.entry(number).or_default().push(path.clone());
            }
        }
        numbers
    };
    paired(numbered(head, main), numbered(main, head))
}

fn paired(
    head: BTreeMap<u32, Vec<String>>,
    main: BTreeMap<u32, Vec<String>>,
) -> Vec<MigrationCollision> {
    let mut collisions = Vec::new();
    for (number, heads) in head {
        for main_path in main.get(&number).into_iter().flatten() {
            for head_path in &heads {
                collisions.push(MigrationCollision {
                    number,
                    head_path: head_path.clone(),
                    main_path: main_path.clone(),
                });
            }
        }
    }
    collisions
}

#[cfg(test)]
mod tests {
    //! Over real Git: each patch is `git diff --binary --full-index` from the
    //! retained head to main, with rename detection on and off.
    use super::*;
    use std::{path::Path, process::Command};

    const DIR: &str = "crates/aq-server/migrations";

    fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }
    fn commit(dir: &Path) -> String {
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "--allow-empty", "-m", "fixture"]);
        String::from_utf8(git(dir, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .into()
    }
    fn write(dir: &Path, name: &str, content: &str) {
        std::fs::write(dir.join(DIR).join(name), content).unwrap();
    }
    /// `(retained head, main)` from one base: the head adds `head_files`, main `main_files`.
    fn fork(head_files: &[&str], main_files: &[&str]) -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git(p, &["init", "-q", "--initial-branch=main"]);
        std::fs::create_dir_all(p.join(DIR)).unwrap();
        write(p, "0354_task_lease_handles.sql", "-- base\n");
        commit(p);
        git(p, &["checkout", "-q", "-b", "task"]);
        for f in head_files {
            write(p, f, &format!("-- head {f}\n"));
        }
        let head = commit(p);
        git(p, &["checkout", "-q", "main"]);
        for f in main_files {
            write(p, f, &format!("-- main {f}\n"));
        }
        let main = commit(p);
        (dir, head, main)
    }
    fn collisions(head_files: &[&str], main_files: &[&str]) -> Vec<MigrationCollision> {
        let (dir, head, main) = fork(head_files, main_files);
        let [renames, plain] = ["-M", "--no-renames"].map(|detect| {
            let patch = git(
                dir.path(),
                &["diff", "--binary", "--full-index", detect, &head, &main],
            );
            migration_collisions(&patch).unwrap()
        });
        assert_eq!(renames, plain, "rename detection changed the verdict");
        plain
    }

    #[test]
    fn a_number_main_already_took_is_a_collision() {
        let found = collisions(
            &["0355_delivery_hold_settlements.sql"],
            &["0355_dead_node_release_receipts.sql"],
        );
        assert_eq!(
            found,
            [MigrationCollision {
                number: 355,
                head_path: format!("{DIR}/0355_delivery_hold_settlements.sql"),
                main_path: format!("{DIR}/0355_dead_node_release_receipts.sql"),
            }]
        );
    }

    #[test]
    fn distinct_numbers_and_unrelated_files_are_no_collision() {
        assert!(
            collisions(
                &["0356_delivery_hold_settlements.sql"],
                &["0355_dead_node_release_receipts.sql"]
            )
            .is_empty()
        );
        assert!(collisions(&[], &["0355_dead_node_release_receipts.sql"]).is_empty());
    }

    #[test]
    fn complete_listings_find_the_same_collision_as_the_patch() {
        let path = |name: &str| format!("{DIR}/{name}");
        let shared = path("0297_slot_release_target.sql");
        let head = [shared.clone(), path("0298_environment_modules.sql")];
        let main = [
            shared,
            path("0298_delivery_merge_resolutions.sql"),
            path("0299_retained_publication_stale_markers.sql"),
            format!("{DIR}/README.md"),
        ];
        assert_eq!(
            catalog_collisions(&head, &main),
            [MigrationCollision {
                number: 298,
                head_path: path("0298_environment_modules.sql"),
                main_path: path("0298_delivery_merge_resolutions.sql"),
            }]
        );
        assert!(catalog_collisions(&main, &main).is_empty());
        assert!(catalog_collisions(&[], &main).is_empty());
    }

    #[test]
    fn a_patch_this_reader_cannot_parse_proves_nothing() {
        assert!(migration_collisions(b"not a patch\n").is_err());
        assert_eq!(migration_collisions(b""), Ok(vec![]));
    }
}
