//! The path-scoped judgement over a scratch repository standing in for
//! central aq-git, with a small patch limit so that each read over it is
//! refused as aq-git refuses one over 4194304 bytes.
use super::*;
use crate::{
    DeliveryError,
    external_merge::tests::{Repo, run},
};
use std::sync::Mutex;

/// aq-git over `repo`: `diff.patch` and `diff.patch.paths` refuse a patch
/// over `limit` bytes; `listed` caps the changed-path listing.
struct Git<'a> {
    repo: &'a Repo,
    limit: u64,
    listed: usize,
    /// Each path-scoped read: (base, target, selection).
    reads: Mutex<Vec<(String, String, Vec<String>)>>,
}
impl<'a> Git<'a> {
    fn new(repo: &'a Repo, limit: u64) -> Self {
        Self {
            repo,
            limit,
            listed: 1024,
            reads: Mutex::new(Vec::new()),
        }
    }
    fn diff(&self, base: &str, target: &str, paths: &[String]) -> Patch {
        let mut args = vec!["--literal-pathspecs", "diff", "--binary", "--full-index"];
        args.extend(["-M", base, target, "--"]);
        args.extend(paths.iter().map(String::as_str));
        let out = std::process::Command::new("git")
            .current_dir(self.repo.path())
            .args(&args)
            .output()
            .unwrap();
        assert!(out.status.success());
        let bytes = out.stdout;
        Patch {
            base: base.into(),
            target: target.into(),
            size: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(&bytes)),
            bytes,
        }
    }
    fn bounded(&self, patch: Patch) -> Result<Patch, PatchError> {
        if patch.size > self.limit {
            return Err(PatchError::LimitExceeded { limit: self.limit });
        }
        Ok(patch)
    }
}
#[async_trait::async_trait]
impl Lineage for Git<'_> {
    async fn contains(&self, ancestor: &str, descendant: &str) -> Result<bool, DeliveryError> {
        self.repo.contains(ancestor, descendant).await
    }
    async fn patch(&self, base: &str, target: &str) -> Result<Patch, PatchError> {
        self.bounded(self.diff(base, target, &[]))
    }
    async fn paths_patch(
        &self,
        base: &str,
        target: &str,
        mut paths: Vec<Vec<u8>>,
    ) -> Result<(Patch, String), PatchError> {
        paths.sort_unstable();
        paths.dedup();
        let names: Vec<String> = paths
            .iter()
            .map(|p| String::from_utf8(p.clone()).unwrap())
            .collect();
        self.reads
            .lock()
            .unwrap()
            .push((base.into(), target.into(), names.clone()));
        let mut selection = Sha256::new();
        for path in &paths {
            selection.update(path);
            selection.update([0]);
        }
        let patch = self.bounded(self.diff(base, target, &names))?;
        Ok((patch, hex::encode(selection.finalize())))
    }
    async fn migrations(&self, commit: &str) -> Result<Vec<String>, PatchError> {
        let dir = crate::delivered_ancestry::MIGRATIONS;
        let listed = run(self.repo.path(), &["ls-tree", "--name-only", commit, dir]);
        Ok(listed.lines().map(str::to_owned).collect())
    }
    async fn changed(&self, base: &str, target: &str) -> Result<Option<Vec<Vec<u8>>>, PatchError> {
        let args = ["diff", "--no-renames", "--name-only", base, target];
        let listed = run(self.repo.path(), &args);
        let paths: Vec<Vec<u8>> = listed.lines().map(|l| l.as_bytes().to_vec()).collect();
        Ok((paths.len() <= self.listed).then_some(paths))
    }
}

const LIMIT: u64 = 4096;
const MIGRATION: &str = "crates/aq-server/migrations/";

/// `lines` numbered lines tagged `tag`: about 20 bytes each.
fn text(tag: &str, lines: usize) -> String {
    (0..lines).map(|n| format!("{tag} line {n:06}\n")).collect()
}

/// `a.txt` as the result left it: its first line edited.
fn edited() -> String {
    text("a", 40).replacen("a line 000000", "A line 000000", 1)
}

/// The result's migration, stamped `number`.
fn ours(number: u32) -> String {
    format!(
        "CREATE TABLE ours(\n    id UUID PRIMARY KEY,\n    kind TEXT NOT NULL,\n    \
         recorded_at_ms BIGINT NOT NULL\n);\nCREATE INDEX ours_recorded ON ours(recorded_at_ms);\n\
         UPDATE meta SET value='{number}' WHERE key='state_format_version';\n"
    )
}

/// base -> retained: the result edits the first line of `a.txt` and creates 80 small files and
/// one migration, together far over [`LIMIT`]; each file's own change is far
/// under it. Then main gains `other.txt` and the head merges main.
fn history() -> (Repo, String, String) {
    let repo = Repo::new();
    std::fs::create_dir_all(repo.path().join(MIGRATION)).unwrap();
    repo.on("main").write("a.txt", &text("a", 40));
    let base = repo.commit();
    repo.on("aq/task").write("a.txt", &edited());
    for n in 0..80 {
        repo.write(&format!("f{n:02}.txt"), &text(&format!("f{n}"), 40));
    }
    repo.write(&format!("{MIGRATION}0010_ours.sql"), &ours(10));
    let retained = repo.commit();
    (repo, base, retained)
}

/// The head: `edit` applied on the task branch after `retained`.
fn later(repo: &Repo, edit: impl FnOnce(&Repo)) -> String {
    repo.switch("main").write("other.txt", &text("main", 400));
    repo.commit();
    repo.switch("aq/task");
    repo.merge("main");
    edit(repo);
    repo.commit()
}

#[tokio::test]
async fn an_original_over_the_limit_is_judged_path_by_path() {
    let (repo, base, retained) = history();
    let git = Git::new(&repo, LIMIT);
    assert!(matches!(
        git.patch(&base, &retained).await,
        Err(PatchError::LimitExceeded { .. })
    ));
    let head = later(&repo, |repo| {
        // A disjoint later edit of a file the result edited keeps its change.
        let mut a = edited();
        a.push_str("appended later\n");
        repo.write("a.txt", &a);
        // The migration renumbered, its stamp the only change.
        run(
            repo.path(),
            &[
                "mv",
                &format!("{MIGRATION}0010_ours.sql"),
                &format!("{MIGRATION}0011_ours.sql"),
            ],
        );
        repo.write(&format!("{MIGRATION}0011_ours.sql"), &ours(11));
    });
    let proven = judge(&git, &base, &retained, &head, true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(proven.evidence["paths"], 82);
    assert_eq!(proven.evidence["sha256"].as_str().unwrap().len(), 64);
    assert_eq!(
        proven.renumbered,
        vec![Renumbering {
            from: format!("{MIGRATION}0010_ours.sql"),
            to: format!("{MIGRATION}0011_ours.sql"),
            from_number: 10,
            to_number: 11,
        }]
    );
    let reads = git.reads.lock().unwrap().clone();
    // Every read stayed under the limit; later reads cover the renumbering.
    assert!(reads.iter().any(|(_, _, paths)| {
        paths.contains(&format!("{MIGRATION}0011_ours.sql"))
            && paths.contains(&format!("{MIGRATION}0010_ours.sql"))
    }));
    // Groups the later history never touched need no original read.
    let originals = reads.iter().filter(|(b, _, _)| *b == base).count();
    assert!(
        originals < reads.len() / 2,
        "{originals} of {}",
        reads.len()
    );
    // The same reads give the same evidence.
    let again = judge(&git, &base, &retained, &head, true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again, proven);
    // Without renumbering (an ancestry receipt) the move is not excused.
    assert_eq!(
        judge(&git, &base, &retained, &head, false).await.unwrap(),
        Err(Refused::Unverifiable {
            path: Some(format!("{MIGRATION}0010_ours.sql")),
            why: "a created file moved later",
        })
    );
}

#[tokio::test]
async fn a_lost_change_over_the_limit_is_refused_by_path() {
    for (path, content, expected) in [
        (
            "f41.txt",
            None,
            Refused::Reverted {
                path: "f41.txt".into(),
            },
        ),
        (
            "a.txt",
            Some(text("a", 40)),
            Refused::Reverted {
                path: "a.txt".into(),
            },
        ),
        (
            "f07.txt",
            Some(text("other", 40)),
            Refused::Unverifiable {
                path: Some("f07.txt".into()),
                why: "a created file changed later",
            },
        ),
    ] {
        let (repo, base, retained) = history();
        let git = Git::new(&repo, LIMIT);
        let head = later(&repo, |repo| match &content {
            Some(content) => {
                repo.write(path, content);
            }
            None => std::fs::remove_file(repo.path().join(path)).unwrap(),
        });
        let refused = judge(&git, &base, &retained, &head, true).await.unwrap();
        assert_eq!(refused, Err(expected), "{path}");
    }
}

#[tokio::test]
async fn a_path_over_the_limit_on_its_own_is_named() {
    let (repo, base, _) = history();
    repo.switch("aq/task").write("big.txt", &text("big", 400));
    let retained = repo.commit();
    let git = Git::new(&repo, LIMIT);
    // Untouched later, the large path still holds what the original made.
    let head = later(&repo, |_| {});
    assert!(
        judge(&git, &base, &retained, &head, true)
            .await
            .unwrap()
            .is_ok()
    );
    // Edited later, its own change cannot be read: refused by name.
    let head = later(&repo, |repo| {
        repo.write("big.txt", &text("bigger", 400));
    });
    assert_eq!(
        judge(&git, &base, &retained, &head, true).await.unwrap(),
        Err(Refused::Unverifiable {
            path: Some("big.txt".into()),
            why: PATH_OVER_LIMIT,
        })
    );
}

#[tokio::test]
async fn an_incomplete_listing_proves_nothing() {
    let (repo, base, retained) = history();
    let head = later(&repo, |_| {});
    let git = Git {
        listed: 10,
        ..Git::new(&repo, LIMIT)
    };
    assert_eq!(
        judge(&git, &base, &retained, &head, true).await.unwrap(),
        Err(Refused::Unverifiable {
            path: None,
            why: LISTING_INCOMPLETE,
        })
    );
    assert!(git.reads.lock().unwrap().is_empty());
}
