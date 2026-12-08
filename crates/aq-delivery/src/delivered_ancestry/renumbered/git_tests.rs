//! Server #465 over real Git: the retained result created migration 0220,
//! main took 0220 to 0230 first, and the branch reached main with the
//! migration renamed to 0231 and its stamp rewritten (220 to 231). Every patch
//! here is `git diff --binary --full-index` between scratch commits.
use super::super::{Survival, survival, survival_renumbered};
use super::Renumbering;
use std::{os::unix::fs::PermissionsExt, path::Path, process::Command};

const DIR: &str = "crates/aq-server/migrations";
const NAME: &str = "terminal_retention_confirmations";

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

fn migration(number: u32, name: &str) -> String {
    format!("{DIR}/{number:04}_{name}.sql")
}
/// Another migration, unlike the result's, stamped `number`.
fn other(number: u32) -> String {
    format!(
        "ALTER TABLE t{number} ADD c INT;\nUPDATE meta SET value='{number}' WHERE key='state_format_version';\n"
    )
}
/// The migration body of server #465, stamped `number`.
fn sql(number: u32) -> String {
    format!(
        "-- attempt.terminal_retention.confirm: one immutable record per attempt.\n\
         CREATE TABLE profiled_terminal_retention_confirmations (\n \
         attempt_id UUID PRIMARY KEY,\n \
         node_id UUID NOT NULL,\n \
         operation_id UUID NOT NULL,\n \
         UNIQUE(node_id,operation_id)\n);\n\
         CREATE FUNCTION profiled_terminal_retention_guard() RETURNS trigger LANGUAGE plpgsql AS $$\n\
         BEGIN\n RETURN NEW;\nEND $$;\n\n\
         UPDATE meta SET value='{number}' WHERE key='state_format_version';\n"
    )
}

struct Repo(tempfile::TempDir);
impl Repo {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "--initial-branch=main"]);
        git(dir.path(), &["config", "core.fileMode", "true"]);
        std::fs::create_dir_all(dir.path().join(DIR)).unwrap();
        Self(dir)
    }
    fn write(&self, name: &str, content: &str) -> &Self {
        std::fs::write(self.0.path().join(name), content).unwrap();
        self
    }
    fn remove(&self, name: &str) -> &Self {
        std::fs::remove_file(self.0.path().join(name)).unwrap();
        self
    }
    fn mode(&self, name: &str, mode: u32) -> &Self {
        let permissions = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(self.0.path().join(name), permissions).unwrap();
        self
    }
    fn commit(&self) -> String {
        git(self.0.path(), &["add", "-A"]);
        git(
            self.0.path(),
            &["commit", "-q", "--allow-empty", "-m", "fixture"],
        );
        String::from_utf8(git(self.0.path(), &["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .into()
    }
    fn diff(&self, base: &str, target: &str, extra: &[&str]) -> Vec<u8> {
        let mut args = vec!["diff", "--binary", "--full-index"];
        args.extend_from_slice(extra);
        args.extend_from_slice(&[base, target]);
        git(self.0.path(), &args)
    }
    /// The retained result: base (main up to 0219), then the head that adds
    /// migration 0220 and edits `lib.rs`.
    fn retained() -> (Self, String, String) {
        let repo = Self::new();
        let base = repo
            .write(&migration(219, "earlier"), &other(219))
            .write("lib.rs", "one\n")
            .commit();
        let head = repo
            .write(&migration(220, NAME), &sql(220))
            .write("lib.rs", "two\n")
            .commit();
        (repo, base, head)
    }
    /// Main's own 0220 to 0230, merged in; the result's migration renamed to
    /// 0231 with `content`, plus `extra` files.
    fn updated(&self, content: &str, extra: &[(&str, &str)]) -> String {
        for number in 220..=230 {
            self.write(
                &migration(number, &format!("main_{number}")),
                &other(number),
            );
        }
        self.remove(&migration(220, NAME));
        self.write(&migration(231, NAME), content);
        for (path, text) in extra {
            self.write(path, text);
        }
        self.commit()
    }
    fn judged(&self, (base, head, main): (&str, &str, &str)) -> (Survival, Vec<Renumbering>) {
        self.judged_with((base, head, main), &["-M"])
    }
    fn judged_with(
        &self,
        (base, head, main): (&str, &str, &str),
        flags: &[&str],
    ) -> (Survival, Vec<Renumbering>) {
        let original = self.diff(base, head, flags);
        let later = self.diff(head, main, flags);
        survival_renumbered(&original, &later)
    }
}

fn unverifiable(path: &str, why: &'static str) -> (Survival, Vec<Renumbering>) {
    let path = Some(path.into());
    (Survival::Unverifiable { path, why }, Vec::new())
}

#[test]
fn a_migration_only_renumbered_with_its_stamp_is_delivered() {
    let (repo, base, head) = Repo::retained();
    let main = repo.updated(&sql(231), &[("other.rs", "from main\n")]);
    let renumbering = Renumbering {
        from: migration(220, NAME),
        to: migration(231, NAME),
        from_number: 220,
        to_number: 231,
    };
    assert_eq!(
        repo.judged((&base, &head, &main)),
        (Survival::Intact, vec![renumbering])
    );
    // The other callers' judgment is unchanged: the created file moved.
    let original = repo.diff(&base, &head, &["-M"]);
    let later = repo.diff(&head, &main, &["-M"]);
    assert_eq!(
        survival(&original, &later),
        Survival::Unverifiable {
            path: Some(migration(220, NAME)),
            why: "a created file moved later"
        }
    );
    // Without rename detection Git shows a deletion: never a renumbering.
    assert_eq!(
        repo.judged_with((&base, &head, &main), &["--no-renames"]).0,
        Survival::Reverted {
            path: migration(220, NAME)
        }
    );
}

#[test]
fn the_spaced_stamp_spelling_is_renumbered_too() {
    let repo = Repo::new();
    let spaced = |n: u32| {
        sql(n).replace(
            &format!("value='{n}' WHERE key='state_format_version'"),
            &format!("value = '{n}' WHERE key = 'state_format_version'"),
        )
    };
    let base = repo.write("lib.rs", "one\n").commit();
    let head = repo.write(&migration(220, NAME), &spaced(220)).commit();
    let main = repo.updated(&spaced(231), &[]);
    let (survival, renumbered) = repo.judged((&base, &head, &main));
    assert_eq!(survival, Survival::Intact);
    assert_eq!(renumbered[0].to, migration(231, NAME));
}

#[test]
fn every_other_path_is_still_judged() {
    let (repo, base, head) = Repo::retained();
    let main = repo.updated(&sql(231), &[("lib.rs", "one\n")]);
    assert_eq!(
        repo.judged((&base, &head, &main)),
        (
            Survival::Reverted {
                path: "lib.rs".into()
            },
            Vec::new()
        )
    );
    let (repo, base, head) = Repo::retained();
    let main = repo.updated(&sql(231), &[("lib.rs", "three\n")]);
    assert_eq!(
        repo.judged((&base, &head, &main)),
        unverifiable("lib.rs", "the same file changed again later")
    );
}

#[test]
fn edited_or_reverted_sql_is_not_a_renumbering() {
    let path = migration(220, NAME);
    let more = "a renumbered migration changed more than its stamp";
    // A further edit beside the stamp.
    let (repo, base, head) = Repo::retained();
    let edited = sql(231).replace("NOT NULL,\n operation", "NULL,\n operation");
    let main = repo.updated(&edited, &[]);
    assert_eq!(
        repo.judged((&base, &head, &main)),
        unverifiable(&path, more)
    );
    // The stamp rewritten to another number than the file's.
    let (repo, base, head) = Repo::retained();
    let main = repo.updated(&sql(232), &[]);
    assert_eq!(
        repo.judged((&base, &head, &main)),
        unverifiable(&path, more)
    );
    // Renamed with its old stamp: no index line, nothing renumbered.
    let (repo, base, head) = Repo::retained();
    let main = repo.updated(&sql(220), &[]);
    assert_eq!(
        repo.judged((&base, &head, &main)),
        unverifiable(&path, "a renumbered migration kept its old stamp")
    );
    // The stamp removed.
    let (repo, base, head) = Repo::retained();
    let main = repo.updated(&sql(231).replace("UPDATE meta", "-- UPDATE meta"), &[]);
    assert_eq!(
        repo.judged((&base, &head, &main)),
        unverifiable(&path, more)
    );
    // The migration deleted: the creation is reverted.
    let (repo, base, head) = Repo::retained();
    let main = repo.remove(&path).commit();
    assert_eq!(
        repo.judged((&base, &head, &main)),
        (Survival::Reverted { path }, Vec::new())
    );
}

#[test]
fn ambiguous_copies_and_other_names_are_not_a_renumbering() {
    let path = migration(220, NAME);
    // A second migration with the same name beside the renamed one.
    let (repo, base, head) = Repo::retained();
    let twin = migration(232, NAME);
    let main = repo.updated(&sql(231), &[(&twin, &sql(232))]);
    assert_eq!(
        repo.judged((&base, &head, &main)),
        unverifiable(&path, "another migration with the same name appears later")
    );
    // Git's copy detection names the second destination as a copy.
    let flags = ["-M", "-C", "--find-copies-harder"];
    let judged = repo.judged_with((&base, &head, &main), &flags);
    assert!(
        matches!(judged.0, Survival::Unverifiable { .. }),
        "{judged:?}"
    );
    assert!(judged.1.is_empty());
    // A rename to a lower number, or another description.
    for to in [migration(210, NAME), migration(231, "other_name")] {
        let (repo, base, head) = Repo::retained();
        repo.remove(&path).write(&to, &sql(231));
        let main = repo.commit();
        assert_eq!(
            repo.judged((&base, &head, &main)),
            unverifiable(&path, "a created migration moved to another name")
        );
    }
    // Out of the catalog directory.
    let (repo, base, head) = Repo::retained();
    repo.remove(&path).write("0231_x.sql", &sql(231));
    let main = repo.commit();
    assert_eq!(
        repo.judged((&base, &head, &main)),
        unverifiable(
            &path,
            "a created migration moved out of the migration catalog"
        )
    );
    // A mode change with the rename.
    let (repo, base, head) = Repo::retained();
    let to = migration(231, NAME);
    repo.updated(&sql(231), &[]);
    let main = repo.mode(&to, 0o755).commit();
    assert_eq!(
        repo.judged((&base, &head, &main)),
        unverifiable(
            &path,
            "a renumbered migration's destination is not a new regular file"
        )
    );
}

#[test]
fn a_file_outside_the_catalog_moved_later_stays_unverifiable() {
    let repo = Repo::new();
    let base = repo.write("lib.rs", "one\n").commit();
    let head = repo.write("notes_0220.sql", &sql(220)).commit();
    let main = repo
        .remove("notes_0220.sql")
        .write("notes_0231.sql", &sql(231))
        .commit();
    assert_eq!(
        repo.judged((&base, &head, &main)),
        unverifiable("notes_0220.sql", "a created file moved later")
    );
}
